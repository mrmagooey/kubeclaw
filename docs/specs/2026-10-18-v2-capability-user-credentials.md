# v2 per-user capability credentials (forgejo #118)

Status: approved by the maintainer in chat (2026-10-17: "Fix the remaining open issues"; design choices: a 120 s per-call
broker token, no pod binding). Branch `feat/capability-user-credentials` off `v2` @ 7de25eae (after the #109 merge).

## 1. Problem

A capability can only use credentials shared across every principal (catalog `credentials`, granted to `svc:<cap>` and
fetched by the G6b exchange). A connector for a per-user upstream (GitHub, Jira, Grafana) must therefore hold ONE shared
upstream account, so every KubeClaw user acts as that account: user A can read anything it can see, and upstream audit
logs cannot tell users apart. Tool Jobs already solve this with per-user service descriptors (secret backends, spec 4.3,
`crates/coordinator/src/secrets/resolve.rs`); capabilities never receive them.

## 2. Design summary

A capability manifest declares `user_credentials: ["<service name>", ...]`, naming operator `per_user` service TEMPLATES.
On every model-visible `tools/call` from a turn, the coordinator resolves those names for the turn's principal with the
SAME refusal rules a tool Job uses, mints one short-lived broker token carrying the resulting descriptors, and sends it to
the capability in a new sensitive header. The capability (or its auth sidecar) presents that token to the broker's
`/s/<service uuid>/...` route exactly as a tool Job does, and the broker stamps the USER's upstream secret.

Nothing in the broker's `/s/` checks changes: `owner == pri`, the template flag, host binding, private-space deny and no
redirects all apply as today.

## 3. Manifest

- New field on the capability manifest: `user_credentials: Vec<String>`, default empty (absent in JSON = empty). Column
  `capability_manifest.user_credentials TEXT[] NOT NULL DEFAULT '{}'` (migration `0046_capability_user_credentials.sql`).
- `kubeclaw-admin registry put` / `PUT /admin/registry/capabilities/<name>` refuses with `400`:
  - more than 16 DISTINCT names (`MAX_SVC_DESCRIPTORS`);
  - a name that fails `valid_service_name`.
  Repeats are deduplicated at resolve time and do not count against the cap.
- The manifest schema `crates/proto/schemas/manifest-capability.schema.json` (`additionalProperties: false`) gains
  `user_credentials`: optional array of strings, `maxItems: 16`; `crates/proto/tests/schemas.rs` covers it. The admin
  validation reuses `crate::secrets::service_spec::valid_service_name` per item.
- Store plumbing: `CapabilityManifest` (and `ExistingCapability`, `get_capability`, the admin GET round trip) carry the
  field; `put_capability`'s change comparison includes the column (a change resets capability health and is reported as
  updated, like `credentials`); `PutOutcome::Updated` gains `old_user_credentials` and `log_capability_put` logs old and
  new `user_credentials` next to the credential sets. `CapabilityRow` and `load_all_capability_manifests` select it, so
  it reaches the `ToolSource::Capability` arm as `capability.user_credentials`.
- Validation does NOT look the names up (a template may be created after the capability, as for `credentials`). An id that
  is not an active operator `per_user` template is refused per call (section 4).
- `user_credentials` is independent of `credentials`: the catalog `credentials` path and the G6b exchange are unchanged.
- Tool manifests are unchanged (they already name templates in `credentials`).

## 4. Per-call resolution (coordinator)

In `turn/mod.rs`'s `ToolSource::Capability` arm (the `capability:<name>` grant gate has already run), when the
capability's `user_credentials` is non-empty, steps 1-3 run FIRST, before the existing identity-token and delegation
mints; then `epoch = health.epoch`, then the call. Every refusal in steps 1-3 returns before `record_outcome`, so a
user-specific refusal never affects capability health or the breaker:

1. **D0, as for tool Jobs:** the turn principal must hold `credential:<name>` (verb Invoke, channel ceiling applies) for
   EVERY distinct declared name, via the existing `authorize_credential` (so every decision is audited). Any deny fails
   the call with `capability tool <name> is not permitted to use credential(s) <ids> for this principal` (the tool-Job
   text with `tool` → `capability tool`). D0 runs for every declared name, so a refused call still leaves one audit row
   per name checked.
2. **Resolve** each distinct name with a new `resolve_capability_user_credentials(deps, principal, origin, names)` in
   `secrets/resolve.rs`: the name must be an operator service (`owner_user_id IS NULL`) with scope `per_user`; then the
   existing `per_user` path (status gate, `require_direct`, `require_enabled_user`, `require_keyed`, `user_descriptor`).
   A static catalog id, a shared service or an unknown name is `Unavailable` (logged; a capability uses shared services
   through the exchange). The first refusal fails the WHOLE call with `ResolveError::user_message()` (`... needs a direct
   conversation`, `This needs your key for <name> ...`, `<name> is awaiting admin approval`, `<name> is not available`).
   No capability request is made. There is no partial grant.
3. **Mint** (after checking a broker origin is configured; none → `<name> is not available`, no mint) with a new `KeyRing::mint_user_credentials(workload, pri, svc, turn_id, ttl)`: `typ` broker, `sub = pri =
   <principal uuid>`, `workload = "capability:<name>"`, `creds = []`, the descriptors, `exp = now + ttl`, `svc_exp = exp`,
   and a new claim `tid = <turn id>`. `ttl` is `USER_CREDENTIAL_TTL = 120 s`; the function refuses a `ttl` above 120 s
   and an empty `svc`. It is a thin wrapper: `mint_services_signed` gains a `tid` parameter (empty from every existing
   caller) and with a 120 s ttl `svc_exp = exp` falls out of the existing rule. Adding `tid` to `Claims` means every
   `Claims { .. }` literal gains `tid: String::new()` (token.rs mint paths, `sign_claims_unchecked_for_tests`,
   `e2e/tests/secret_backends.rs` ~590, broker and coordinator test literals). The existing
   `check_service_descriptors` (owner == pri, no duplicates, ≤ 16) runs. A mint failure
   fails the call with `capability tool <name> could not be called: user credentials unavailable for this turn` (fixed
   text, logged with the error).
4. **Send** on that one `tools/call` only:
   - header `x-kubeclaw-user-credentials: <broker token>`, marked sensitive (like `x-kubeclaw-delegation`);
   - request `_meta["kubeclaw/user_services"] = {"<name>": "<broker origin>/s/<service uuid>", ...}` (one entry per
     resolved name; non-secret). If no broker origin is configured the call fails as `<name> is not available`. The
     origin is `ServiceContext.broker_base_url` (the in-cluster `broker.<ns>.svc.cluster.local` origin), the same one
     an out-of-namespace capability already reaches for `/keys` and the G6b exchange; the guide says so.
   - **Where the token travels:** NOT in `CallContext` (it derives `Debug`/`Clone`/`PartialEq` and the test fake records
     it). `CallContext` gains only the non-secret `user_services: BTreeMap<String, String>` that `meta()` emits.
     `call_tool_with_meta` gains a separate `user_credentials: Option<&UserCredentialToken>` parameter, where
     `UserCredentialToken` is a newtype whose `Debug` prints `<redacted>`; `HttpMcpClient` passes it down to
     `send_with_id` as a sensitive header (bundle the optional delegation and user-credential headers into one
     `SensitiveHeaders` struct instead of adding a positional argument). `call_tool` (hooks, gateway) passes `None`.
     `FakeCapability` records the raw token behind a test-only accessor (never through `Debug`).
5. **Result:** `map_broker_codes` is applied to the capability result with a `ServiceGrant { per_user_names: <the
   resolved names>, ..Default::default() }` (signature unchanged), so a broker
   `secret_missing` / `binding_mismatch` refusal the capability passes through gains the same `/secret <name>` hint as a
   tool Job.

A capability with an empty `user_credentials` behaves exactly as today: no header, no `_meta` key, no extra queries.

The header and the `_meta` key are NEVER sent on `initialize`, `notifications/initialized`, `tools/list`, health probes,
hook calls (`kubeclaw/on_*`), task polls, or the gateway's nested `/mcp` calls; only the model-visible turn call path
builds them. Scheduled turns and task follow-ups are not direct, so they always refuse a declared user credential.

## 5. Broker

- `Claims` gains `tid: String` (`#[serde(default, skip_serializing_if = "String::is_empty")]`): existing tokens stay
  byte-identical. `verify` does not interpret it.
- The `/s/` audit line (`dynamic_audit_text`, which gains a `tid: &str` parameter passed from `audit(&claims, ..)` as
  `&claims.tid`) appends ` turn=<tid>` at the END of the line when `tid` is non-empty (escaped like the other fields), so
  existing prefix matches in tests and e2e still hold; update the exact-match unit tests. This is what lets an operator tie an upstream call to the turn that caused it.
- No other broker change: the `/s/` handler already authorizes a user-owned descriptor by `owner == pri`.

## 6. Capability side (guide + reference)

- **Guide** (`docs/capability-author-guide.md`): a new subsection `### Per-user credentials` after "Third-party
  credentials": declare `user_credentials`, the operator creates the `per_user` template and grants
  `credential:<name>` to users, the user keys it with `/secret <name>` in a direct message; on each call read the URL from
  `_meta["kubeclaw/user_services"]["<name>"]` and send the `x-kubeclaw-user-credentials` header's token to the broker
  as `x-kubeclaw-token`. Rules: use the token only for the call it arrived with; never cache it beyond the
  call; never log it; never forward it anywhere but the broker; act only after the identity token verified (section 5b).
  The refusal messages and the accepted risks (section 9) are listed. The §5i header table lists the new header.
- **Reference:** `reference/capability-external` gains a tool `user_service` that reads the URL from `_meta`, GETs it
  with the header's token as `x-kubeclaw-token`, and returns `user_service status=<n> body=<body>`; without the header it
  returns `user_service no_user_credentials`. Its manifest declares `user_credentials: ["<e2e template name>"]` in the e2e
  registration only.
- **Auth proxy** (`reference/capability-auth-proxy`, #115): out of scope; it fronts the identity token, not the broker.

## 7. Tests

**Unit**
- `resolve_capability_user_credentials`: template + direct + enabled + keyed → descriptor with `owner = principal`,
  `template = true`; not direct → `NeedsDirect`; not keyed → `NotKeyed`; disabled user → `Unavailable`; pending →
  `Pending`; shared service / catalog id / unknown / user-owned (another user's or own) service → `Unavailable`;
  duplicates deduplicated; first refusal wins.
- `mint_user_credentials`: round-trips `tid`, `pri`, `svc`, `svc_exp == exp`; refuses `ttl > 120 s`, empty `svc`, an
  owner ≠ pri; a token without `tid` serialises byte-identically to before.
- `dynamic_audit_text` with and without `tid`.
- `CallContext::meta` includes `kubeclaw/user_services` only when set; the `SensitiveHeaders` bundle sets the header (marked sensitive)
  only when a token is present.
- Registry validation: 17 distinct names → 400; an invalid name → 400; 16 + repeats → accepted.

**Integration** (`crates/coordinator/tests/`, pg fixture `kubeclaw_test_support::fresh_db()`; the turn-loop test uses
`HttpMcpClient` behind `TurnDeps.capabilities` pointed at a wiremock server (the `capability_mcp.rs` pattern) so the
real header is observed; seed with the `common::{seed_service, grant_role, seed_capability}` helpers plus a user
`secret_meta` row for keying; `TurnContext.origin = TurnOrigin::direct()` and `TurnDeps.services` with a
`broker_base_url`):
- A turn through the real turn loop against an in-process MCP server: direct + keyed → the server sees the header and
  the `_meta` URL; the token verifies with the coordinator keyring, `pri` = the user, `tid` = the turn id, `exp - now ≤
  120`; group turn → no request reaches the server and the model sees `needs a direct conversation`; not keyed → the
  `/secret` message; capability without `user_credentials` → no header; D0 deny → no request.
- `tools/list`, health probe and hook calls to the same capability never carry the header.
- Broker (`crates/broker/tests/`): a `/s/` request with a minted user-credential token stamps the user's secret and the
  audit line contains `turn=`; another user's descriptor in the same token shape is refused at mint (and, forged, by the
  broker as today).

**e2e** (`e2e/tests/capability_user_credentials.rs`, calls `ensure_control_plane()`):
- Fixtures: the upstream echo and keying helpers of `secret_backends.rs` (`prep`, `key_service`, `echoed`/
  `echoed_header`) and the external-capability registration of `capability_credentials.rs` (`external_manifest`,
  `ext_ready`); the group turn via the support crate's `say_kind(.., "group", ..)`; the broker log via the same
  kubectl-logs helper `secret_backends.rs` uses. `reference/capability-external` is rebuilt by `e2e/build-images.sh`.
- Register a `per_user` template pointing at the in-cluster upstream echo used by `secret_backends.rs`, grant
  `credential:<template>` to the e2e user, key it for user A, register `capability-external` with
  `user_credentials: [<template>]`.
- Direct turn as user A calling `user_service` → `status=200` and the upstream saw user A's secret (and not B's).
- User B (not keyed) → the `/secret` message, and the upstream saw no request.
- A non-direct turn as user A → `needs a direct conversation`.
- The broker log has an audit line with `turn=<that turn id>`.

**Docs gate** (`e2e/tests/docs_capability_user_credentials.rs`): the guide subsection names the manifest field, the
header, the `_meta` key, the 120 s lifetime and the refusal messages; the CHANGELOG `[0.1.0]` bullet cites #118.

## 8. Docs

Guide subsection (section 6), the §5i header table row, a line in the registry manifest field table, and a CHANGELOG
`[0.1.0]` Added bullet citing #118.

## 9. Accepted risks

1. **No pod binding.** The token is a pure bearer: anyone holding it within 120 s can spend THAT user's declared
   template services through the broker. It reaches only the capability endpoint the operator registered, over the same
   transport as the identity token (TLS when the endpoint is `https`).
2. **Whole-call refusal.** A capability that declares `user_credentials` has every tool refused outside direct turns or
   for users who have not keyed. A capability with some tools that need no user credential should be split into two
   capabilities.
3. **One token per call, all declared services.** The token carries every declared service the user can use, not only
   the one the tool needs (the coordinator does not know which tool uses which service).
4. **Revocation lag of at most 120 s**, after which a disabled user, deleted key or rejected template stops working
   (the broker does not re-check user status; the bound is the token's `exp`).
5. **Forged hint:** a capability can put a `{"code":"secret_missing"}` body in its result and trigger the
   coordinator-voice `/secret <name>` hint, limited to its declared names (the same exposure as a tool Job).

## 10. Out of scope

User-owned services (`/secret` services a user registers themselves) for capabilities; per-tool credential declaration;
pod or audience binding of the token; tasks and gateway calls carrying user credentials; non-HTTP backends (#105). `on_turn_pre` (only) carries them since the hook-extensions spec, best effort and direct turns only.

## 11. Done when

Workspace and e2e gates green (each run reviewed), merged to `v2`, pushed to forgejo, #118 closed with a comment linking
the guide subsection.
