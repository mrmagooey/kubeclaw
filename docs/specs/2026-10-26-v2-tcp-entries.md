# v2 `tcp` catalog entries: raw TCP CONNECT for tools

Date 2026-10-26. Branch `feat/tcp-entries` off v2 @ 7f7b4a2f. Tool-pod programme item 3 of 5. Builds on
`docs/specs/2026-10-25-v2-https-proxy.md` (item 2), whose numbering (H1-H18) is referenced as-is.

## 1. Problem

A tool Job's only egress is the broker. After item 2, a tool can CONNECT to a *named, publicly resolving* host on any
port a `public` entry lists. It still cannot reach:
- an operator's internal TCP services (a database, an SMTP relay, an LDAP server, an ssh jump host), which resolve to
  private space or are addressed by IP;
- any IP-literal destination.

There is also no catalog kind that says "raw TCP" rather than "public https". ssh, SMTP and DB clients therefore cannot
run as tools.

## 2. Goals and non-goals

Goals:
- A sixth catalog kind, `tcp`, which an operator uses to approve raw TCP to named hosts and/or IPv4 CIDRs on explicit
  ports.
- Reachable only by HTTP CONNECT on the broker's existing listener, with the same token, SSRF, pin, cap, audit and timeout
  machinery as public CONNECT.
- Tool Jobs whose credentials name a tcp entry get the proxy environment, plus one broker host:port variable for non-URL
  clients.

Non-goals:
- UDP, ICMP and raw sockets (item 4: operator egress profiles).
- IPv6 (decided in item 5: not built, docs/specs/2026-10-27-v2-tool-pod-small.md M10).
- Credential stamping or TLS origination on a tcp stream (it is opaque).
- An in-product forwarder for clients without CONNECT support (documented recipes instead).
- A per-entry idle timeout (recorded as a follow-up).

## 3. Decisions

| # | Decision |
|---|---|
| T1 | **A new kind.** `{ "id": "...", "tcp": { "hosts": [...], "cidrs": [...], "ports": [...] } }`. CONNECT-only: `Catalog::route` never returns a tcp entry, so a path-mode request naming one gets the same answer as an unknown id. Tunnel entries and their typ-`tunnel` rule (T19 of the tunnel spec) are unchanged; a typ-broker token still can never open a Tunnel entry. |
| T2 | **Shape.** `TcpPolicy { hosts: Vec<String>, cidrs: Vec<Ipv4Net>, ports: Vec<u16> }`, `deny_unknown_fields`. At least one of `hosts`/`cidrs` is non-empty. `ports` is required, non-empty, 1..=65535, with no default. No `credential_ref`, `position` or `websocket` (schema). |
| T3 | **Admission.** The authority (normalised per H7's normalisation) is admitted by a tcp entry if its port is in `ports` and either: (i) it is an IPv4 literal, parsed strictly with `Ipv4Addr::from_str` (so `0x7f.1`, `010.0.0.1` and `127.1` are not literals and, failing DNS-name validation, are refused), contained in one of `cidrs`; or (ii) it is a DNS name matching a `hosts` pattern (the public patterns: exact or `*.suffix`; a bare `*` is refused). |
| T4 | **Dial filter.** Literal and name share one path. The candidate address list is the literal itself (one element, no DNS), or the single lookup's answers. It is filtered by `filter_dynamic_addrs(addrs, internal_ranges, api_server, allow = tcp.cidrs)`. The non-overridable deny-list always applies. A private/shared-space address survives only inside `cidrs`. A public address survives. **`cidrs` does not confine names**: a `hosts` name resolving to a public address outside `cidrs` is dialled. This is intended (a name is the operator's grant). It is stated in INSTALL and the schema description and pinned by a test. |
| T5 | **`cidrs` validation.** Each must be a valid IPv4 CIDR that neither contains nor is contained in any deny-list range (E6 list, `KUBECLAW_INTERNAL_RANGES`, API server). This is the rule `validate_ranges` applies to Range. A catalog with a tcp entry needs `KUBECLAW_INTERNAL_RANGES`, as Range/public already do (`needs_internal_ranges`). Public CIDRs are allowed. |
| T6 | **Tunnel shadowing.** CONNECT matches Tunnel entries first, so a tcp entry admitting a Tunnel entry's exact `tunnel_host:tunnel_port` would be silently shadowed. Catalog validation refuses the catalog when any tcp entry admits a Tunnel entry's authority (by `hosts` pattern or by a literal `tunnel_host` inside `cidrs`, with the port in `ports`). |
| T7 | **Holders.** Any typ-broker token whose `creds` name the entry: tools, and capabilities with delegation-minted broker tokens (as H15). |
| T8 | **One candidate list.** After the Tunnel exact match (unchanged), the candidates are Public and Tcp entries named in the token's creds, in catalog order, each admitting the authority by its own rule. A literal authority can only have tcp candidates (public refuses literals). The first candidate whose filter leaves a survivor wins, and its first survivor is the pinned dial (H4 generalised). |
| T9 | **Same envelope as public.** Credential (H3), 407 challenge (H6), statuses (section 5), per-(entry, sub) cap of 32 (H9, the same counter keyed by entry id), 10 s dial and 300 s idle. |
| T10 | **Audit.** Open/denied/close lines as public's, with `kind=tcp` when the chosen or matched entry is tcp. For denials with no chosen entry: `kind=tcp` when the authority is an IPv4 literal (only tcp could admit it); otherwise `kind=public`, unchanged from item 2 and already pinned. |
| T11 | **Job env.** Item 2's injection triggers when the Job's creds name a Public **or** Tcp entry (`has_connect_cred`). Injected: `KUBECLAW_PROXY_TOKEN`, `HTTPS_PROXY`, `https_proxy` (unchanged), plus `KUBECLAW_PROXY_HOSTPORT=<broker host:port>`, the broker's address for socat/ncat/ssh. All four are reserved names; a catalog env of the same name is dropped only when injected (as H14). A tcp-only Job's `HTTPS_PROXY` makes an https call to a non-admitted host fail with 403 from the proxy rather than a network error, which is documented. |
| T12 | **Clients without CONNECT.** No product helper. tool-author-guide documents: `socat TCP-LISTEN:<lport>,fork,bind=127.0.0.1 PROXY:<host>:<dest-host>:<dest-port>,proxyport=<p>,proxyauth=kubeclaw:$KUBECLAW_PROXY_TOKEN`; `ncat --proxy $KUBECLAW_PROXY_HOSTPORT --proxy-type http --proxy-auth kubeclaw:$KUBECLAW_PROXY_TOKEN`; ssh `ProxyCommand` with either; git `core.sshCommand`; `curl --proxytunnel` for curl-supported schemes. It also states that the tool image must contain socat or ncat (with a one-line Dockerfile example). |
| T13 | **Idle timeout.** Fixed 300 s, documented with keepalive recipes (ssh `ServerAliveInterval=60`, libpq `keepalives_idle`, which only works when the client sends app-level traffic; a TCP keepalive is not app data, so the guide says a long-idle session must send app traffic or reconnect). A follow-up note for a per-entry knob goes in PROJECT-STATE. |
| T14 | **Item-2 spec amendment.** H7's "never an IP literal" and section 5's "IP literal ... 403" row become "never an IP literal for a public entry; a literal is admitted only by a tcp entry's `cidrs`". The item-2 spec text and any docs pin of that wording are updated. |
| T15 | **Startup WARN** (item 2's H12) fires when the catalog has a Public or Tcp entry and `KUBECLAW_BROKER_PROXY_URL` is unset. |
| T16 | **Broker NetworkPolicy.** The broker can only dial what its egress NetworkPolicy admits. INSTALL section 8 gains a `broker-egress-tcp` example (the entry's cidrs/ports). The e2e overlay opens the fixture used by the tests. No change to tool-pod policies (tools reach only broker:8443). |

## 4. Design

### 4.1 Broker

- `catalog.rs`:
  - `Destination::Tcp { tcp: TcpPolicy }`, appended last.
  - `validate_tcp_entries` (T2, the T3 pattern rules, T6), called where `validate_public_entries` is.
  - `validate_ranges` also checks each tcp `cidrs` (T5); `needs_internal_ranges` counts tcp.
  - `tcp_admits(host, port) -> Result<(), TcpError>` (panics on non-Tcp, like `public_admits`).
  - `route` excludes Tcp.
- `crates/proto/schemas/catalog.schema.json`: a sixth `oneOf` arm with the T4 sentence in its description. Arm-count and
  key-drift tests updated.
- `public.rs`:
  - `public_candidates` becomes `connect_candidates` (Public ∪ Tcp per T8).
  - `pick_public_dial` becomes `pick_connect_dial`, which takes the allow list per entry kind.
  - A helper `parse_ipv4_literal(host) -> Option<Ipv4Addr>` (strict).
- `connect.rs`: `public_connect` keeps its steps (a)-(h) with:
  - (c) host validation: a literal is acceptable if it parses strictly; otherwise `validate_host`;
  - (d) `connect_candidates`;
  - (e) no lookup for a literal;
  - the audit kind per T10.
  - The permit map is unchanged (keyed by entry id).

### 4.2 Coordinator

- `has_public_cred` becomes `has_connect_cred` (Public or Tcp).
- `proxy_for` returns the authority. The proxy env block appends `KUBECLAW_PROXY_HOSTPORT` after `https_proxy`.
- Reserved names are extended.
- The startup WARN predicate includes Tcp.

### 4.3 Deploy

- `deploy/base`: none.
- e2e manifests: a tcp catalog entry (or entries) for the fixture, plus the broker egress NetworkPolicy for it.

## 5. Errors

As item 2 section 5, with these rows changed or added:

| Case | Status | Audit |
|---|---|---|
| IPv4 literal (strict) with no tcp entry in creds admitting it | 403 | denied, sub, `kind=tcp` |
| non-strict numeric host (`127.1`, `0x7f.1`) | 403 | denied, sub (fails `validate_host`) |
| name admitted by a tcp entry whose answers are all filtered | 403 | denied, reason denied / not_ipv4, `kind=tcp` |
| tcp entry chosen, cap reached / dial failure | 503 / 502 | denied, `kind=tcp` |
| path-mode request naming a tcp entry id | as an unknown entry id | unchanged |

## 6. Security

- The deny-list is never openable (T4/T5). A literal must be inside `cidrs` and `cidrs` is deny-list-clean.
- No DNS rebinding: one lookup, pinned dial.
- The stream is opaque. Per H16, an admitted host:port may carry any protocol; the operator's `hosts`/`cidrs`/`ports` are the bound.
- A broker-typ token still cannot open a Tunnel entry (T1, T6).
- Token echo (H18) applies as before; `KUBECLAW_PROXY_HOSTPORT` carries no secret.

## 7. Testing

- **Unit (broker catalog/public):**
  - tcp schema and validation: neither hosts nor cidrs; empty or zero ports; a `*` pattern; a cidr overlapping the deny-list either way; Tunnel shadowing by pattern and by literal; `needs_internal_ranges`.
  - `tcp_admits` table.
  - Strict literal parse table (`10.0.0.1` yes; `127.1`, `0x7f.0.0.1`, `010.0.0.1`, `1.2.3.4.5` no).
  - `connect_candidates` mixing Public and Tcp in catalog order.
  - `pick_connect_dial`:
    - a private answer inside / outside cidrs;
    - a public answer outside cidrs is dialled (T4 pin);
    - a deny-listed literal can never be inside cidrs (validation), and a filter on a literal works.
  - `route` never returns tcp.
- **Broker integration (`crates/broker/tests/tcp_connect.rs`):**
  - A raw TCP upstream that speaks first (a banner) is reached by literal and by name. The banner arrives through the pipe; open and close audit lines carry `kind=tcp`.
  - Port outside → 403.
  - Literal outside cidrs → 403 `kind=tcp`.
  - Name resolving to private space outside cidrs → 403, with a positive control inside.
  - No credential → 407; a wrong-typ token → 403; a token not naming the entry → 403.
  - Public and tcp in one token: catalog order wins.
  - The cap is shared per entry.
- **Coordinator:** a tcp-only cred gets all four vars in order. A non-connect cred gets none. Reserved-name drop. WARN predicate.
- **E2E:**
  - (a) A probe pod reaches a non-HTTP TCP fixture on the minikube network through the broker by IP literal (`curl --proxytunnel` or socat; the bytes the fixture sends prove the pipe). Literal outside cidrs → 403. The broker audit line is `kind=tcp`.
  - (b) A tool Job whose creds name a tcp entry has `KUBECLAW_PROXY_HOSTPORT` in its spec. Via the injected `HTTPS_PROXY`, `reference/tool-http-get` reaches the https fixture through a tcp entry naming that host (proves injection and tcp admission end to end without a new vehicle mode).
  - (c) A docs pin file.

## 8. Docs

- INSTALL:
  - the catalog section's tcp arm with the T4 sentence;
  - the `KUBECLAW_INTERNAL_RANGES` requirement;
  - section 8 `broker-egress-tcp`;
  - the env table row for `KUBECLAW_BROKER_PROXY_URL` mentions tcp.
- tool-author-guide: env vars (T11), recipes and the image requirement (T12), idle timeout (T13).
- capability-author-guide: one line (tcp via CONNECT with the broker token).
- Item 2 spec: the T14 amendment.
- `CHANGELOG.md` `[0.1.0]`: one entry.
- `docs/PROJECT-STATE.md`: an un-numbered note "merged to `v2`" with risks:
  - opaque stream;
  - `cidrs` does not confine names;
  - the 300 s idle follow-up;
  - the image needs socat/ncat for non-CONNECT clients.

## 9. Open questions

None blocking. Low-confidence call: T13 (fixed idle timeout).
