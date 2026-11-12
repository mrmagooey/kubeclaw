# KubeClaw v2 — external secret backends, dynamic services and per-user credentials

STATUS: APPROVED — design decided with the user in conversation (U1–U10), remaining
questions self-answered via auto-develop; coherence review round 1 rejected (1 blocker,
majors), round 2 approved with minors (all folded in below), 2026-10-10.
Base: `v2` @ `6be9811b`. Branch `feat/secret-backends`.

Binding authority: `docs/specs/2026-09-12-v2-architecture-design.md` (§5.3 `SecretStore`:
"Vault/ESO slot in behind the trait"; the broker is the only egress and the only holder
of upstream secrets), `docs/specs/2026-09-24-v2-m2d-egress.md` (E6 deny-list, E14 no
redirects / no proxy env), `docs/specs/2026-10-08-v2-capability-credentials.md` (G6b
exchange), `docs/specs/2026-10-09-v2-device-bound-identity.md` (pre-model interception,
`conversation_kind`).

## 1. Goal

The user: *"Look at how secrets are handled; eg how can a channel start a tool with an
api token, how do users do CRUD operations on secrets. Ideally kubeclaw provides the
interface to another secret management system (eg vault, aws secrets) rather than
implementing its own version."*

Today: upstream secrets live in one hand-made k8s Secret (`broker-credentials`) mounted
into the broker and read by a sync, file-only `SecretStore`; services are a static
operator catalog loaded at start; there is no CRUD (only `kubectl`) and no per-user
credential. This spec makes KubeClaw the **interface** to an external secret store,
adds operator and end-user CRUD, and lets users add their own services within an
operator boundary.

### 1.1 User decisions (binding)

| # | Decision |
|---|---|
| U1 | Secret CRUD by operators (shared credentials) AND end users (their own). |
| U2 | Per-user credentials are static API keys / PATs. OAuth "connect account" is later; nothing here may preclude it. |
| U3 | End users enter a key by pasting it in chat; KubeClaw intercepts it. |
| U4 | Paste is accepted only in DIRECT (1:1) conversations. |
| U5 | Backends: Kubernetes Secrets and HashiCorp Vault KV v2, in-process behind an async trait (AWS etc. later = one impl each). |
| U6 | Operator secrets are either **managed** (KubeClaw writes the value) or **external** (a pointer to a value someone else owns; never written or deleted by KubeClaw). |
| U7 | A service's credential scope is `shared` or `per_user`. No fallback between them. |
| U8 | Users may add new services. Modes A (operator-curated), B (self-service with admin approval), C (full self-service inside an operator boundary) are all admin-enableable. |
| U9 | The broker learns about dynamic services from a coordinator-signed descriptor in the broker token; the broker keeps no registry copy. |
| U10 | (a) the broker derives per-user managed paths from the token's verified principal; (b) managed and external storage are physically separate; (d) docs say plainly: k8s backend = zero-dependency default, Vault recommended for production, broker compromise = all secrets. No envelope encryption (rely on etcd encryption at rest). |

### 1.2 Non-goals

OAuth connect; per-user credentials for capabilities (shared services via G6b only);
AWS/GCP backends; envelope encryption; services without a credential; a user HTTP API;
migrating IRC `credential_mode: local` secrets; raw TCP; multi-replica broker cache
coherence; backend-to-backend migration tooling (switching backends = re-enter secrets).

## 2. Concepts

- **Static catalog** (unchanged file/ConfigMap): Host, Range, Tunnel, Verify entries.
  LLM keys stay here. `credential_ref.kind` widens (§4.5).
- **Service** (new, Postgres, coordinator-owned): a credentialed HTTPS destination.
  - *Operator service*, `owner = NULL`, scope `shared` (uses a shared secret) or
    `per_user` (a **template**: the operator fixes the host, each user supplies a key).
  - *User service*, `owner = <user>`, always `per_user`, created by that user.
- **Secret** (value in the backend, metadata in Postgres `secret_meta`):
  - shared managed — admin wrote the value; key = admin-chosen name.
  - shared external — pointer (`k8s:<name>#<key>` or `vault:<path>#<field>`).
  - user managed — bound 1:1 to exactly one service (own or template), key = **service
    uuid**, stored together with its host binding.
- **Boundary** (static config `kubeclaw-service-policy`): what users may add.
- **Modes** per principal through grants: none ⇒ A; `services:propose` ⇒ B;
  `services:create_own` ⇒ C.

## 3. Data model (migration 0034)

```
service(
  id uuid primary key,
  name text not null,                      -- DNS-label-ish: ^[a-z0-9][a-z0-9-]{0,62}$
  owner_user_id uuid null references "user"(id),   -- NULL = operator
  scope text not null check (scope in ('shared','per_user')),
  host text not null,                      -- lower-case DNS name, no IP literals for user services
  port int not null,
  path_prefix text not null default '',    -- '' or '/…', no query/fragment
  position jsonb not null,                 -- {"type":"bearer"} | {"type":"header","name":…} | {"type":"basic","username":…} | {"type":"body","field":…}
  shared_secret text null,                 -- scope shared: secret_meta.key (owner NULL)
  status text not null check (status in ('pending','active','rejected','disabled','deleting')),
  origin_instance text null, origin_conversation text null,
  created_by text not null, created_at timestamptz not null, updated_at timestamptz not null,
  check (owner_user_id is null or scope = 'per_user'),
  check ((scope = 'shared') = (shared_secret is not null))
)
unique (owner_user_id, name) NULLS NOT DISTINCT

secret_meta(
  owner_user_id uuid null references "user"(id),
  key text not null,                       -- user: service uuid; shared: admin name
  mode text not null check (mode in ('managed','external')),
  external_ref text null,
  version bigint not null,
  updated_at timestamptz not null, updated_by text not null,
  check ((mode = 'external') = (external_ref is not null)),
  check (owner_user_id is null or mode = 'managed')
)
unique (owner_user_id, key) NULLS NOT DISTINCT
```

- A service is **keyed** for a user when a `secret_meta` row exists for
  (user, service uuid) — or, for scope `shared`, for (NULL, `shared_secret`).
- Host, port, path prefix and position of every service (operator or user) are
  **immutable**. Changing them = delete + recreate. (Templates included: a template's
  users' keys are bound to its host.)
- Name rules: user service names are unique per owner and may not equal any operator
  service name or static catalog id; operator service names may not equal any static
  catalog id or any existing user service name. Checked on create, and at coordinator
  startup for static catalog ids (startup fails on a collision).

## 4. Broker

### 4.1 `SecretStore` (crates/broker)

```rust
#[async_trait]
pub trait SecretStore: Send + Sync {
    async fn get(&self, r: &SecretLocator) -> Result<StoredSecret, SecretError>;
    async fn put(&self, r: &SecretLocator, v: &StoredSecret) -> Result<u64 /*version*/, SecretError>;
    async fn delete(&self, r: &SecretLocator) -> Result<(), SecretError>;
}
pub enum SecretError { NotFound, Denied, Unavailable(String) }
pub struct StoredSecret { pub value: Zeroizing<String>, pub binding: Option<HostBinding> }
pub struct HostBinding { pub host: String, pub port: u16 }
```

`SecretLocator` is built **only by the broker**: `Managed { owner: Shared | User(uuid), key }`
or `External(ExternalRef)` or `File { name, key }` (legacy). Implementations:

- `FileSecretStore` — today's, read-only (`put`/`delete` ⇒ `Denied`). Kind `file` and
  legacy `"Secret"`.
- `KubernetesSecretStore` — managed: namespace `kubeclaw-secrets`, one Secret per secret,
  name `kcs-<hex16(sha256(owner‖0x00‖key))>`, labels `kubeclaw.io/secret-owner`
  (`shared` | user uuid), data keys `value`, and for user secrets `host`, `port`.
  External: namespace `kubeclaw-secrets-external` (fixed, never operator-supplied),
  read-only. Broker Role in `kubeclaw-secrets`: get/create/update/delete secrets;
  in `kubeclaw-secrets-external`: get. The broker's ServiceAccount now automounts a
  token (it needs the API); the Role grants nothing in any other namespace.
- `VaultSecretStore` — KV v2, Kubernetes auth with the broker SA (role and mount
  configured by env `KUBECLAW_VAULT_ADDR`, `_VAULT_ROLE`, `_VAULT_KV_MOUNT`,
  `_VAULT_PREFIX`, optional `_VAULT_CA_BUNDLE`); alternatively token auth via
  `KUBECLAW_VAULT_TOKEN_FILE` (re-read on 403) for operators who issue tokens
  out-of-band (e.g. Vault Agent). Managed paths
  `<mount>/data/<prefix>/shared/<key>` and `<mount>/data/<prefix>/users/<uuid>/<key>`,
  fields `value`, `host`, `port`. `put` writes a new version; managed `delete` deletes
  metadata (all versions). External refs `vault:<mount>/<path>#<field>` must NOT be
  under `<mount>/<prefix>/` (refused by coordinator at register and by broker at read).
  Token renewal: re-login on 403/expiry.
- Backend selected by `KUBECLAW_SECRET_BACKEND=file|kubernetes|vault` (default `file`,
  preserving today's behaviour). `file` cannot hold managed secrets: admin `secret set`
  and user pastes answer `backend_read_only`.

### 4.2 Cache

TTL cache (60 s, `KUBECLAW_SECRET_CACHE_SECONDS`) for shared managed and external
values only; per-user values are read from the backend on every request. Own `put`/
`delete` invalidate. Values are `Zeroizing`. Single replica (documented).

### 4.3 Descriptors in the broker token

The coordinator's broker `Claims` gain:

```
pri: String                       // principal id (user uuid) the token acts for
svc: Vec<SvcDescriptor>           // ≤ 16
SvcDescriptor { id: uuid, owner: Option<uuid>, host, port, path_prefix, position,
                secret: Managed { key } | External { r#ref } }
```

On a request to `/s/<uuid>/<rest>` the broker:
1. verifies the token (existing), finds the descriptor with that `id` (else 403 generic);
2. if `owner` is `Some(u)`: requires `u == pri`, requires `secret` is `Managed`, builds
   `Managed{User(u), key}` itself (key must equal `id`), requires the boundary policy
   to be present and to admit host/port (§4.4); an `External` secret on a user-owned
   descriptor is refused;
3. if `owner` is `None`: `Managed{Shared, key}` or `External(ref)` (validated as §4.1);
4. fetches the secret; for user secrets requires `binding == {host, port}` of the
   descriptor, else refuses with code `binding_mismatch`; `NotFound` ⇒ `secret_missing`;
   `Unavailable` ⇒ 503 `secret_store_unavailable`;
5. strips client `Host`, `Authorization`, hop-by-hop headers and the descriptor's
   position header (existing `strip_inbound_auth_headers` path), stamps per position,
   builds `https://<host>:<port><path_prefix>/<rest>` (query passed through), sends via
   the dynamic client (§4.4), no redirects, no proxy env;
6. audit line: principal, service id, owner, host, decision; never the value.

Error codes appear in the JSON body the broker already uses for refusals; the
coordinator maps `secret_missing` / `binding_mismatch` to user-facing tool errors.

### 4.4 Dynamic egress client and boundary

- Separate `reqwest::Client` for dynamic services with a custom DNS resolver: resolve via
  broker-dns, **discard every AAAA/IPv6/v4-mapped answer**, discard every IPv4 in the
  dynamic deny-list, log (warn) host + count of discarded denied addresses; none left ⇒
  refused `destination_denied`. TLS: rustls, webpki roots (plus
  `KUBECLAW_DYNAMIC_CA_BUNDLE` for tests), SNI and certificate validation against the
  hostname. `https` only.
- Dynamic deny-list (non-overridable): the E6 list (loopback, link-local incl.
  169.254.169.254, unspecified, multicast, broadcast), `KUBECLAW_INTERNAL_RANGES`, the API
  server address, **and all private/shared space: 10/8, 172.16/12, 192.168/16,
  100.64/10, 198.18/15, 192.0.0/24, 240/4** — except CIDRs the operator lists in the
  boundary policy's `allow_private_cidrs` (default empty). Each listed CIDR must lie
  inside the private/shared set above and must neither contain nor be contained in any
  non-overridable E6 range, `KUBECLAW_INTERNAL_RANGES` entry or the API server address
  (bidirectional containment, as E6); the broker refuses to start otherwise.
- `KUBECLAW_INTERNAL_RANGES` is required at startup when `KUBECLAW_SECRET_BACKEND` is not
  `file` or the boundary policy is present.
- Boundary policy file (`KUBECLAW_SERVICE_POLICY_PATH`, ConfigMap
  `kubeclaw-service-policy`, read by broker and coordinator):
  `{"host_patterns": ["*.example.com", "api.acme.io"], "ports": [443], "max_services_per_user": 20, "allow_private_cidrs": []}`.
  `host_patterns` required, no default; `*` alone means any public host (documented
  as making the broker an open HTTPS egress for granted users). Glob: `*` matches one
  or more whole labels only at the left edge. Absent file ⇒ user services disabled
  (coordinator refuses creation; broker refuses user-owned descriptors). Both log the
  effective state at startup. Operator services are not subject to `host_patterns`
  (operator-trusted) but are subject to the deny-list and https.
- Opt-in kustomize component `deploy/components/dynamic-egress`: adds to `broker-egress`
  TCP 443 to `0.0.0.0/0` except cluster ranges and the private ranges above.
  INSTALL documents a Cilium `toFQDNs` alternative (doc only).

### 4.5 Static catalog

`credential_ref.kind` becomes `enum ["Secret", "file", "k8s", "vault"]` in all three arms
of `catalog.schema.json`; `Secret` ≡ `file` (`name`/`key` as today); `k8s` ⇒ external
`kubeclaw-secrets-external/<name>#<key>`; `vault` ⇒ `{kind: "vault", path, field}`
(external, outside the managed prefix). Static entries never use managed secrets.

### 4.6 Internal write endpoint

- Port **8444** (`KUBECLAW_INTERNAL_LISTEN`), routes `PUT /internal/secrets` and
  `DELETE /internal/secrets` with JSON `{owner: null|uuid, key, value?, binding?}`.
- Token typ `secret-admin`, `aud = "broker-internal"`, `exp − iat ≤ 30 s`, `jti`
  single-use (in-memory seen-set until exp), claim
  `op = sha256(method ‖ owner ‖ key ‖ host ‖ port ‖ sha256(value))` recomputed by the
  broker. 8443 refuses this typ; 8444 refuses every other typ.
- User-owned writes require `binding`; shared writes forbid it. A binding is written only
  together with a value.
- Response `{version}`. NetworkPolicy: `broker-ingress` allows 8444 only from
  `app: coordinator`; coordinator egress gains 8444; broker Service gains the port.

## 5. Coordinator

### 5.1 Resolution and dispatch

- Manifest `credentials: [id]` resolves a static catalog id or an operator service
  name. Operator `shared` ⇒ descriptor with `Managed{key: shared_secret}` /
  `External{ref}` per its secret_meta; `per_user` template ⇒ the turn principal's key.
  `credential:<id>` invoke grant (D0) unchanged for both.
- Manifest `user_services: true` (new, tool manifests only): the tool's own input schema
  declares a string param `service`; at dispatch the coordinator resolves that name
  among the caller's own services (and templates the tool does not already name),
  status `active`, keyed; mints exactly one descriptor; env
  `KUBECLAW_SERVICE_URL=http://broker:8443/s/<uuid>`. Own services are usable only when
  owner == turn principal; they are not grantable.
- **per_user credentials (own services and templates) are minted only when the turn's
  originating Inbound was DIRECT** (carried from `admit` into the turn; a turn built from
  several Inbounds is DIRECT only if all were). Background tool Jobs mint at dispatch and
  so inherit it. Scheduled turns are not DIRECT ⇒ no per-user credentials (documented).
- Pre-dispatch failures produce a tool error and no Job: not keyed ⇒ "This needs your
  key for <name> — in a direct message send `/secret <name>`"; pending ⇒ "awaiting
  admin approval"; disabled/rejected/deleting ⇒ "not available"; not DIRECT ⇒ "needs a
  direct conversation"; user disabled ⇒ not minted. Broker codes `secret_missing` and
  `binding_mismatch` are surfaced to the model as "your key for <name> is missing /
  no longer matches — send it again with `/secret <name>`".

### 5.2 Chat interception (`/secret`)

In `admit`, alongside the LINK interception, after verify and dedupe, before dm_only,
gates, queue and model. Applies only when `control == NONE`, to the **effective** text
(signed_webhook: the verified body text). Any message whose text, after leading
whitespace, starts with `/secret` (case-insensitive, followed by whitespace or end) is
consumed. It never reaches the model, history, turn queue, audit body or logs (logs:
service name and outcome only). The value is held only in a `Zeroizing<String>`.

Then, in order (each failure ends the exchange with a coordinator-authored reply via the
existing respond path):
1. principal must be a linked, non-anonymous, enabled user;
2. `device::conversation_is_direct` must hold, else: "Not stored. You posted in a group
   conversation — revoke this key at the provider." (still redact, §5.3);
3. forms: `/secret` ⇒ usage; `/secret <name>` ⇒ **preview**; `/secret <name> <value>`
   ⇒ store (value = rest of message trimmed, 1..=8192 bytes);
4. resolve `<name>`: caller's own service by name, else operator `per_user` template;
   else "Unknown service <name>";
5. **preview** (own services): reply "Service **<name>** sends your key to
   **https://<host>:<port><path_prefix>** as <position>.\nDomain: **<registrable
   domain>**\nCreated <ago> by you (via the assistant).\nIf that is right, send
   `/secret <name> <key>` within 10 minutes." Records (user, instance, conversation_ref,
   service uuid, host) in memory, TTL 10 min;
6. **store** for an own service requires an unexpired preview record for the same user,
   instance, conversation and service uuid (consumed on success); else "Not stored —
   first send `/secret <name>` to review where this key will go." Templates need no
   preview;
7. service must be `active` or `pending` (B: users may key before approval);
8. coordinator → broker `PUT /internal/secrets` with binding = service host/port; then
   upsert `secret_meta` (version from broker);
9. reply: "Stored your key for **<name>** (<host>), version N." plus, when the adapter
   did not declare `redaction`, "Delete your message from this chat; if anyone else can
   read it, rotate the key."

Duplicate deliveries are already dropped by dedupe; a re-sent command writes the same
value again. Edits/forwards are new Inbounds.

### 5.3 Redaction (additive proto)

`Features.redaction = 7`, `Inbound.native_message_id = 13`, `CoordinatorMsg` gains
`Redact { conversation_ref, native_message_id }`. After consuming any `/secret` message
carrying a `native_message_id` on an adapter that declared `redaction`, the coordinator
sends `Redact`. Best-effort; never gates storage. Reference implementation:
`reference/channel-matrix` (Conduit `m.room.redaction`). Adapter guide updated.

### 5.4 User tools (built-in, DIRECT conversations only)

- `kubeclaw/services_list` — caller's own services and the templates, with host, status,
  keyed yes/no, version. Offered to every linked user.
- `kubeclaw/service_add {name, url, auth}` — needs `services:propose` or
  `services:create_own` and a present boundary policy. `url`: `https://host[:port][/path]`,
  no userinfo/query/fragment, host a DNS name (no IP literal), port in `ports`, host
  matches `host_patterns`, name rules (§3), ≤ `max_services_per_user`. `auth`: `bearer`
  | `header:<Name>` | `basic:<username>` | `body:<field>`; header names must be valid
  HTTP tokens and not `host`, `content-length`, `transfer-encoding`, `connection`,
  `upgrade`, `te`, `trailer`, `keep-alive`, `proxy-*`, `cookie` or `x-kubeclaw-*`.
  Status `active` (C) or `pending` (B); records origin. Result tells the model the user
  must send `/secret <name>` themselves.
- `kubeclaw/service_remove {name}` — own service: deletes key then row (§5.6); template:
  deletes only the caller's key.

### 5.5 Admin surface

Routes (admin auth as today), all mutations audited without values, no route ever
returns a value:
- `admin:secrets`: `GET /admin/secrets` (metadata, shared + per-user counts by owner),
  `PUT /admin/secrets/:name` (body `{value}` ⇒ managed shared), `POST /admin/secrets`
  (`{name, external_ref}` ⇒ external), `DELETE /admin/secrets/:name` (409 while a
  service references it; managed ⇒ backend delete; external ⇒ pointer only).
- `admin:services`: `GET /admin/services?owner=&status=`, `POST /admin/services`
  (operator service: shared or template), `DELETE /admin/services/:id`,
  `POST /admin/services/:id/approve` (pending|disabled ⇒ active), `/reject`
  (pending ⇒ rejected), `/disable` (⇒ disabled).
- Grants `services:propose`, `services:create_own` are ordinary grants in roles/bindings.
- CLI: `kubeclaw-admin secret set NAME (--from-stdin|--from-file PATH)` (never argv),
  `secret register NAME --ref REF`, `secret rm NAME`, `secret ls`;
  `service add NAME --url URL --auth AUTH (--secret NAME | --per-user)`,
  `service ls [--owner U] [--status S]`, `service rm ID`, `service approve|reject|disable ID`.

### 5.6 Lifecycle

- Delete order is always backend first, then Postgres. On a backend failure the row is
  set `deleting` (never minted) and a coordinator reaper retries every 60 s.
- User disabled ⇒ per-user credentials never minted. User deleted ⇒ their services and
  user secrets (backend first) deleted by the reaper.
- Service deleted ⇒ every user key bound to it deleted (own: one; template: all users').
- Approve/reject ⇒ one coordinator-authored notice to the service's origin conversation
  via the existing follow-up delivery (crates/coordinator/src/task/delivery.rs),
  deferred if the adapter is offline.

## 6. Error handling summary

Every refusal fails closed. Broker wire errors keep the existing generic shape with a
code; detail goes to logs. Backend `Unavailable` never falls back to anything. A
`/secret` failure never echoes the value. Admin `PUT` on the `file` backend answers
`backend_read_only`.

## 7. Security properties (each has a test that fails on its one-line mutation)

P1 a `/secret` message never reaches the model, history, queue, audit body or logs.
P2 a user key is stored only after the user saw a coordinator-authored host preview (own
services). P3 a user key is only ever sent to the host/port it was stored for (broker
binding). P4 a token for user X can never stamp user Y's key. P5 an external ref can
never address the managed area. P6 dynamic services never reach a denied address,
including via DNS that resolves to one. P7 `secret-admin` tokens are refused on 8443,
other tokens on 8444, replays refused, and workload pods cannot reach 8444. P8 per-user
credentials are never minted outside a DIRECT turn. P9 no API/CLI path returns a value.
P10 B/C refused when the policy is absent even with grants.

## 8. Accepted risks

1. Broker compromise exposes every secret on either backend (as today).
2. Coordinator compromise: observes future pastes; can direct shared/external secrets to
   any public host; can use stored user keys only against their bound host.
3. `conversation_kind` is adapter-asserted (same trust as G7 dm_only).
4. Service descriptors in a broker token stop being honoured ≤ 15 min after a disable/delete/reject (the token itself, and its catalog credentials, may live longer).
5. Platforms and third-party adapters may retain the pasted message; redaction is
   best-effort.
6. A look-alike host the user approves in the preview (social engineering residual;
   mitigated by showing the registrable domain).
7. With `host_patterns: ["*"]` and the dynamic-egress component, the broker is an open
   HTTPS egress for granted users.
8. In-memory preview records and the jti seen-set reset on restart (preview: user re-sends
   `/secret <name>`; jti: ≤ 30 s replay of an identical, idempotent write).
9. Scheduled turns cannot use per-user credentials.
10. Single broker replica assumed for cache invalidation.

## 9. Testing (all three levels)

### 9.1 Unit
SecretStore impls (k8s via a mocked API server, Vault via a mock HTTP server): locator
building, owner/key derivation, binding round-trip, NotFound/Denied/Unavailable mapping,
external-ref-in-managed-area refusal (both backends), legacy `Secret` kind; descriptor
validation (owner ≠ pri, external on user-owned, key ≠ id); boundary glob; deny-list
resolver (all denied, mixed, AAAA only, v4-mapped, private ranges); `secret-admin` token
(aud, exp, jti replay, op mismatch, typ on wrong port); `/secret` parser (case,
whitespace, forms, size bounds, effective text); url/auth validation for `service_add`;
name-collision rules; DIRECT propagation.

### 9.2 Integration
Coordinator + Postgres (testcontainers): migration, service/secret_meta constraints,
modes A/B/C via grants, policy absent ⇒ refused, lifecycle and reaper ordering with an
injected backend failure, admin routes + audit rows without values, user tools, one
turn-loop test per new built-in tool, a turn-loop test proving a `/secret` message never
reaches the fake LLM nor history and logs (captured tracing) never contain the value.
Broker + Vault dev container (testcontainers): put/get/delete/version via token auth; broker + coordinator /internal round trip;
cache invalidation; stamping for each position on a dynamic service with client-supplied
`Authorization`/`Host`/position header stripped.

### 9.3 E2E (live minikube, `kubeclaw-e2e`)
Vault dev server deployed in the e2e overlay with Kubernetes auth configured by
cluster-up; one run per backend for the core flow. Target: an HTTPS echo on the minikube
docker network (outside the cluster ranges, as the M2d range-probe fixture), admitted
by the e2e boundary policy's `allow_private_cidrs` (the fixture's /32 only), with
fake-public-dns mapping `api.acme.test` to it and `KUBECLAW_DYNAMIC_CA_BUNDLE` trusting
its cert. A second hostname mapping to a private address NOT in `allow_private_cidrs`
proves the private deny. Scenarios: mode A refused; B
pending → approve → notice delivered → usable; C immediate; paste without preview
refused; preview then paste stored and tool call stamps the header (verified by the
echo); `/secret` in a GROUP refused, not stored, fake LLM never saw it; Matrix redaction
observed; hostname resolving to a cluster IP refused; owner mismatch refused;
binding mismatch after out-of-band edit refused; admin CLI set/rotate (version bump, new
value used); external ref read-only; template "needs your key"; scheduled turn gets no
per-user credential; disabled user refused; a tool pod cannot reach broker:8444.

## 10. Amendments from planning (2026-10-11)

- A1 `SvcDescriptor` carries `template: bool`. For a user-key descriptor (`owner: Some(u)`) the broker applies the boundary policy only when `template == false`; owner == `pri`, `key == id`, host binding, deny-list, https and DNS-name host apply always. Templates therefore work without a boundary policy (mode A). Accepted risk 11: a compromised coordinator can mark a user service as a template to skip `host_patterns`; the binding still pins every stored key to its host.
- A2 `service.owner_user_id` and `secret_meta.owner_user_id` carry no foreign key (rows must outlive a deleted user until the reaper has deleted the backend secrets first); the owner's existence is checked on insert.
- A3 Further migrations: `0035_service_name_exclusion.sql` (operator/user name exclusion trigger), `0036_tool_user_services.sql` (manifest flag column), `0037_service_notice.sql` (durable approve/reject notices for offline adapters).
- A4 Coded broker refusals are JSON `{error, code}`; uncoded ones keep the existing plain-text body. `backend_read_only` is 409.
- A5 Every dynamic-service host must be a DNS name (≥ 2 LDH labels, letter-initial last label); IP literals in any notation are refused for operator services too. Static catalog id `s` is reserved.
- A6 Named operator services reach a tool as `KUBECLAW_SERVICE_<NAME>_URL`; descriptors in a token (`svc_exp`) live ≤ 15 minutes (the token itself keeps its normal lifetime).
