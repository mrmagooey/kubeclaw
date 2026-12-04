# v2 extension SDK and release readiness: capability SDK, channel SDK, versioning policy, packaging

Status: approved r2 (auto-develop; coherent at round 2). Phase 3 scenario 5 ("extension ecosystem (release tags, SDK)") of the 2026-11-29
architectural-review programme (integration branch `programme/arch-review`). Branch `feat/extension-sdk`. Builds on
the release tooling already in the tree (`scripts/release.sh`, `scripts/check-packaging.sh`, `scripts/tests/release_test.sh`) and the
capability and channel guides; style follows `docs/specs/2026-12-01-v2-data-governance.md`.

## 1. Request

User, verbatim: "Deliver all the architectural fixes using auto-develop, then fix all the docs, then sequentially fix the partial and
absent status scenarios". Scenario "Extension ecosystem (release tags, SDK)" (`docs/scenario-gaps.md`, partial): "Guides, conformance
harness, `reference/` vehicles and the README ecosystem table; `scripts/release.sh` and `CHANGELOG.md` exist. No release is tagged or
published (guide section 17), and there is no SDK beyond the `kubeclaw-proto` crate."

Constraints: no outward-facing action (no tag, no push, no publishing to any registry; `scripts/release.sh --publish` is never run);
follow existing patterns; YAGNI; wire formats unchanged. The row cannot become `present` without the maintainer's tag; it stays `partial`
with exactly one remaining item (section 16).

## 2. Scope

In: (A) `kubeclaw-capability-sdk` (identity-token claims and verification, hook argument and result types, an optional key fetcher, an
optional minting key ring); (B) a thin `kubeclaw-channel-sdk` (`ChannelLink`); (C) the broker depends on the capability SDK for the moved
items, with a newtype `KeyRing` and an extension trait, and every old path still compiles; (D) the capability conformance harness depends
on the SDK instead of the broker; (E) ports of four capability vehicles and two channel vehicles; (F) one versioning policy for every
published artifact; (G) packaging, release dry run and CHANGELOG for `0.1.0`; (H) docs and doc tests.

Out: any tag, push, publish, release object or image push (the maintainer's act: `scripts/release.sh 0.1.0 --publish`); crates.io (the
publishable crates are consumed by git `tag =`); a TypeScript or other-language SDK (TS authors keep the documented JOSE recipe); channel
ack, redelivery, attach or resume machinery in the channel SDK; porting `reference/channel-local` (a tunnel probe), `channel-web`,
`channel-matrix`, `channel-irc`, `channel-http`, the TS and satellite repositories, `kc-http-channel` and Signal (other repositories keep
their own code; no satellite repository is touched); a template directory (the ported vehicles are the examples); `ecosystem-pins.sh`;
any change to tokens, proto, hooks or manifests on the wire.

## 3. Facts the design rests on (verified in the tree at `2c2ba776`)

- `crates/broker/src/token.rs` (4753 lines, 103 `#[test]`) holds everything: `Claims`, `SvcDescriptor`, `DelegationClaims`,
  `SecretAdminClaims`, `GroupClaim` (`#[non_exhaustive]`, `new`), `PrincipalClaims` (`names()`), the private `IdentityTokenClaims` (with the
  private `double_option` deserializer), `IdentityClaims` (`#[non_exhaustive]`; constructed only in `verify_identity`),
  `VerifyingKeyRing { verifying_keys: BTreeMap<String,String> }` (`Serialize`, `Deserialize`, `to_jwks`, `verify_identity`,
  `verify_secret_admin`, `verify_secret_admin_at`), `KeyRing { active_kid, active_signing_key, verifying_keys }` (`Debug`, `Clone`; private
  `KeyRingFile`, `fresh_keypair`, `expiry_secs`, `sign<T: Serialize>`, `decoding_key(token)`), the constants `TYP_*`, `PROBE_*`,
  `LIFECYCLE_*`, `TASK_EVENT_PURPOSE`, `IDENTITY_CLAIMS_TOO_LARGE`, `within_token_budget`.
- `verify_identity` errors (anyhow): `token has no kid header`, `unknown signing key id: {kid}`, `verifying key for kid {kid} is invalid:
  {e}`, jsonwebtoken's own errors for signature, `exp` (leeway 0) and `aud` (`set_audience`), and `token typ '{typ}' is not an identity token`.
  It accepts any `purpose`. The secret-admin and delegation verifiers repeat the same kid and key lookup inline.
- Users of the moved items: `crates/broker/src/{proxy,internal,lib}.rs` and `crates/broker/tests/*`; `crates/coordinator/src/{principal_claims,
  secrets/writer,turn/tools,task/events,capability/probe,gateway/mcp,jobs/mod,admin/validation,admin/registry_routes,bin/kubeclaw-coordinator}.rs`
  and about 90 coordinator test files; `crates/store/src/{capability,registry}.rs` (names only, `IdentityClaimsDecl`, unrelated);
  `e2e/tests/*` (via `kubeclaw-broker = { path = "../crates/broker", features = ["test-support"] }`); `conformance/capability/{src,tests}`;
  `reference/capability-{echo,summarise,external,auth-proxy}`. `verify_secret_admin*` is used in `crates/broker/src/internal.rs` (lines 281,
  591, 596), `crates/broker/tests/internal.rs` (656), `crates/coordinator/src/secrets/writer.rs` (472, 601).
- `kubeclaw_broker::` re-exports (`crates/broker/src/lib.rs`) the whole token surface; `proxy.rs` serves `/keys` (`Json<VerifyingKeyRing>`)
  and `/keys.jwks` (`verifying_only().to_jwks()`), and has the test `keys_jwks_serves_the_same_ring_as_keys_including_after_rotation`.
- `conformance/capability` depends on `kubeclaw-broker` (`src/{keys,main,checks}.rs` line 838, `tests/common/mod.rs`) and has a dev-dependency
  on `kubeclaw-coordinator` for `tests/parity.rs` (`path` plus `version`), so `cargo package` cannot resolve it. `conformance/channel` depends
  on proto only (with `version = "0.1.0"`), and `check-packaging.sh` packages only `kubeclaw-proto` and says conformance "cannot be until proto
  is on a registry (amendment A1)".
- The capability vehicles repeat `bearer_token`, `fetch_keys`, `fetch_keys_at_startup` (capped backoff 500 ms to 30 s) and
  `verify_with_refresh` (refresh once, retry once). `capability-external` and `capability-auth-proxy` only deserialize `VerifyingKeyRing`
  from `/keys`, call `verify_identity` and (auth-proxy) read `LIFECYCLE_PURPOSE` and `TASK_EVENT_PURPOSE`; their `KeyRing` use is test-only.
  `capability-echo` also uses `PROBE_PURPOSE`, `IdentityClaims`, and in tests `GroupClaim`, `PrincipalClaims`, `mint_identity_with_purpose`.
- Channel vehicles: `reference/channel-webhook` (364 lines) and `reference/channel-device` (765) each carry `LinkTuning`/`LINK_TUNING`
  (keepalive 15 s, timeout 10 s, while idle, TCP keepalive 60 s, connect timeout 10 s), `coordinator_endpoint`, `connect_once` (credential
  file read per attempt, `x-kubeclaw-channel-credential` metadata, `Register` first, an outbox receiver in `Arc<tokio::Mutex<..>>` that
  survives reconnects) and `run_channel_link`. Webhook's outbox carries `Inbound` (wrapped per message), device's carries `ChannelMsg`.
  Backoff: webhook sleeps then doubles to a 30 s cap and never resets; device doubles then sleeps to a 5 s cap and resets to 500 ms on a clean
  close. Neither sends `x-kubeclaw-channel-instance` (the guide's reference table says reference adapters do; the coordinator's blob listener
  takes it, `crates/coordinator/tests/blob.rs`). Both have `link_tuning_tests` pinning the five values and `coordinator_endpoint`.
- `conformance/channel/tests/device_adapter.rs` runs the device vehicle against the fake coordinator (`run_channel_suite_with`);
  `reference_adapter.rs` runs `channel-http`. `e2e/tests/{signed_webhook,device_identity,...}.rs` run the webhook and device vehicles on the
  cluster. `conformance/capability/tests/reference_capability.rs` runs `capability-echo` against the capability harness.
- Packaging: `[workspace.package]` has `edition`, `version = "0.1.0"`, `license`, `repository` and no `rust-version`; `rust-toolchain.toml`
  pins 1.98.1 (cargo 1.98.1, which packages several workspace crates together against a local overlay). `check_versions` in `release.sh`
  requires every non-`publish = false` crate to use `version.workspace = true` and every `kubeclaw-*` path dependency that carries a
  `version` to carry the release version. `release.sh` builds the two conformance kits via `e2e/images.Dockerfile` (copies `crates`,
  `reference`, `conformance` whole) and already prints the exact maintainer steps at the end of a dry run (`print_publish_commands`).
  `scripts/tests/release_test.sh` builds a fake workspace (`crates/proto`, `crates/store`, `conformance/channel`; no capability crate).
- `CHANGELOG.md`: `[Unreleased]` (lines 7-166, mostly coordinator behaviour), `[0.1.0] - 2026-10-15` (lines 167-end, "Not tagged yet"). Git
  tags are only the three milestone markers. The README "Versioning" paragraph and guide section 17 say no release exists and policy covers
  only `channel.proto`, `Register.features` and the channel harness.
- `e2e/gate/affected.map`: `Cargo.toml`, `Cargo.lock`, `crates/proto/*` select `@full`; files under `crates/`, `reference/`, `conformance/`
  that no rule matches select `@full`; `~crates/broker/*` is a fallback rule. Highest accepted risk is 428 (next 429).
- The e2e images build every vehicle (`e2e/images.Dockerfile`: capability-echo, -summarise, -external, -auth-proxy; channel-webhook,
  channel-device) so the ports run on the cluster.

## 4. Decision table (effective set)

"Log" is the id in the approved decision log; r2 rows replace r1 rows of the same number.

| # | Log | Decision |
|---|---|---|
| D1 | E1 | Rust crates in this workspace only. TypeScript authors keep stock `jose` against `/keys.jwks` (a tested snippet in guide 5b). |
| D2 | E2' | `kubeclaw-capability-sdk` (section 5): HTTP-free core; feature `fetch` (`KeyClient`); feature `mint` (signing `KeyRing`, "authors don't need this"). |
| D3 | E3', r2 item 1 | The broker depends on the SDK with `mint`. SDK `mint` owns a minimal `KeyRing`; the broker `KeyRing` is a newtype with `Deref`/`DerefMut` plus its broker-specific methods (section 7). |
| D4 | r2 item 2 | `VerifyingKeyRing` moves with `to_jwks` and a public decoding-key lookup; `verify_secret_admin*` become the broker's `SecretAdminVerify` extension trait. |
| D5 | r2 item 5 | Purpose-specific verifiers are new additive helpers; `verify_identity` semantics and error texts are unchanged. |
| D6 | E4' | The capability harness depends on the SDK (`mint`), not the broker; the coordinator dev-dependency becomes path-only. |
| D7 | E5', r2 item 3 | Thin `kubeclaw-channel-sdk`: `ChannelLink` (section 6), no ack machinery, no jitter. |
| D8 | E6', r2 item 6 | Ports: `capability-echo`, `capability-summarise` (SDK `fetch`), `capability-external`, `capability-auth-proxy` (SDK core only, verification alone), `channel-webhook`, `channel-device`. |
| D9 | E7' | One tag versions proto, harnesses and both SDKs. 0.x rule unchanged; SDK "breaking" = a removed or changed public Rust API; JSON contracts best effort (section 10). |
| D10 | E8' | No new flag. Multi-package `cargo package`, an out-of-tree consumer per SDK, a metadata check, `rust-version = "1.98.1"` (section 11). |
| D11 | E9' | Release `0.1.0` (never tagged; every proto change since the `0.1.0` heading is additive). CHANGELOG `[0.1.0]` restructured (section 12). |
| D12 | E10' | A doc test parses the README ecosystem table (`e2e/tests/docs_ecosystem.rs`); no `ecosystem-pins.sh`. |
| D13 | E11 | No satellite repository changes; the guide gains "Moving from `rev =` to `tag =`". |
| D14 | E12' | The scenario row stays `partial`; one remaining item (section 16). |
| D15 | E13' | Tests at three levels (section 14), including a pinned JOSE recipe and compiled rustdoc examples. |
| D16 | r2 item 7 | Version `0.1.0`; a golden token captured from the PRE-move code is the first plan task. |

## 5. `kubeclaw-capability-sdk` (`crates/capability-sdk`)

Package metadata: `version.workspace`, `edition.workspace`, `license.workspace`, `repository.workspace`, `rust-version.workspace`,
`description = "SDK for KubeClaw capabilities: identity-token verification, hook types, optional key fetching"`. Not `publish = false`.
Lib name `kubeclaw_capability_sdk`.

**Dependencies.** Core: `serde` (derive), `serde_json`, `anyhow`, `jsonwebtoken = "9"` (as the broker: `default-features` as there),
`base64 = "0.22"`. Feature `fetch` (off by default): `reqwest = { version = "0.12", default-features = false, features = ["rustls-tls",
"json"] }`, `tokio` (`sync`, `time`), `tracing`. Feature `mint` (off by default): `ed25519-dalek = { version = "2", features = ["alloc",
"pkcs8", "rand_core"] }`, `rand = "0.8"`. Dev: `kubeclaw-proto = { path = "../proto", version = "0.1.0" }` (the `schemas` feature, for the hook
round-trip tests), `tokio` (`macros`, `rt`), `axum` for the `KeyClient` test server, `tempfile`. `default = []`. MSRV 1.98.1.

**Public API, always on** (moved verbatim from `kubeclaw-broker::token`; same names, derives, `#[non_exhaustive]`, doc text):
- Constants: `TYP_IDENTITY`, `PROBE_SUBJECT`, `PROBE_PURPOSE`, `LIFECYCLE_SUBJECT`, `LIFECYCLE_PURPOSE`, `TASK_EVENT_PURPOSE`.
- Types: `GroupClaim` (`new`), `PrincipalClaims` (`names`), `IdentityClaims`, and `#[doc(hidden)] pub struct IdentityTokenClaims` (the wire
  struct, now `pub` so the broker's test code and golden test can sign it; its `double_option` stays private).
- `VerifyingKeyRing` (`Debug`, `Clone`, `Serialize`, `Deserialize`; JSON `{"verifying_keys": {kid: base64url}}` unchanged) with:
  `from_public_keys(impl IntoIterator<Item = (String, [u8; 32])>) -> Self` (the public constructor: base64url-encodes the keys),
  `to_jwks()`, `verify_identity(&self, token, expected_audience) -> anyhow::Result<IdentityClaims>` (body unchanged except that the kid and key
  lookup calls `decoding_key`; identical error texts), and `decoding_key(&self, token) -> anyhow::Result<jsonwebtoken::DecodingKey>` (the
  public lookup primitive: no `kid` header, unknown kid and an invalid key give the three error texts above; documented as returning a
  `jsonwebtoken` 9 type, so the SDK's `jsonwebtoken` major is part of its API).
- New additive helpers, all thin wrappers over `verify_identity` plus one check, each with the error text `token purpose '{p}' is not
  '{expected}'` (or `... has no purpose` when absent):
  `verify_call(token, aud)` (purpose must be absent: an ordinary turn call), `verify_probe`, `verify_lifecycle`, `verify_task_event`
  (purpose equals `PROBE_PURPOSE`, `LIFECYCLE_PURPOSE`, `TASK_EVENT_PURPOSE`). `verify_identity` itself stays "accepts any purpose".
- `bearer_token(authorization_header_value: &str) -> Option<&str>`: the text after `Bearer ` (exactly one scheme, case-sensitive as in the
  vehicles), else `None`.

**`hooks` module** (always on; `serde` only). Typed argument structs, one per proto schema, `#[derive(Debug, Clone, PartialEq, Serialize,
Deserialize)]`, with `#[serde(deny_unknown_fields)]` only where the schema says `additionalProperties: false`, optional members
`Option<_>` with `skip_serializing_if`: `OnAttachmentArgs { attachments: Vec<Attachment> }` (`Attachment`: `kind` (serde `type`: `image`,
`audio`, `document` as `AttachmentKind`), `data`, `handle`, `mime_type` (`mimeType`), `index`, `sha256`, `size`, `name`), `OnTurnPreArgs {
turn_kind, first_turn, text }`, `OnTurnPostArgs { turn_kind, outcome, text, reply, tools: Vec<ToolRecord { name, source, outcome,
duration_ms }>, tools_truncated, usage: Option<TurnUsage { input_tokens, output_tokens, model_calls }> }`, `OnTurnReplyArgs { turn_kind,
reply, text, rich: Option<Rich { attachments, links }> }`, `OnToolCallArgs { tool, source, turn_kind, arguments: serde_json::Value,
capability, raw_tool, agent_started_via }`, `OnToolResultArgs { tool, source, is_error, turn_kind, content, agent_started_via }`,
`OnTaskCompleteArgs { event, event_id, occurred_at, task_id, principal, status, origin_capability, origin_tool: Option<String>,
channel_instance, created_at, ended_at, progress_note: Option<String>, description, result, result_truncated }` (tolerates unknown fields as
the schema does), `LifecycleArgs { principal, event: LifecycleEvent (disabled, enabled, erased), event_id, occurred_at }`. Enums
(`TurnKind`, `ToolSource`, `TurnOutcome`, `TaskStatus`, ...) carry the schema's values as `snake_case` variants; an unknown value is a
deserialize error (the schemas are closed enums). Result: `HookResult { is_error (isError), content: Vec<Content { kind (type), text }>,
meta (_meta): Option<HookMeta> }` with `HookMeta` (`kubeclaw/user_message`, `kubeclaw/verdict`, `kubeclaw/consumed`, `kubeclaw/retain:
Vec<Retain { index, text }>`, `kubeclaw/notice`, `kubeclaw/arguments`) and constructors `HookResult::text(..)`, `::veto(..)` kept to
what the guides document (no behaviour beyond the schema). Manifest, catalog, tool and egress schemas stay schema-only (no types).
Every hook type has a test that a minimal and a maximal sample validates against its proto schema (`kubeclaw_proto::validate`) and
round-trips through serde to an equal value (section 14).

**Feature `fetch`.** `KeyClient`: `new(http: reqwest::Client, broker_url: impl Into<String>) -> Self` (empty ring), `from_ring(ring,
broker_url)` (tests), `async fn fetch(&self) -> anyhow::Result<VerifyingKeyRing>` (one `GET {broker_url}/keys`, error texts as the vehicles'),
`async fn connect(http, broker_url) -> Self` (retries `fetch` with capped exponential backoff 500 ms to 30 s forever, `tracing::warn!` per
failure; the startup contract of the vehicles), `async fn verify_with_refresh(&self, token, expected_audience) ->
anyhow::Result<IdentityClaims>` (verify against the cache; on failure `fetch` once, replace the cache if that succeeded, verify once more;
a failed refresh keeps the stale cache; the second error is returned), and `ring(&self) -> VerifyingKeyRing` (clone). The cache is a
`tokio::sync::RwLock<VerifyingKeyRing>`. There is no time-based refresh and no jitter.

**Feature `mint`** ("authors don't need this: it signs tokens, which only the broker does in production; the capability harness and tests use
it"). `KeyRing` (`Debug`, `Clone`; private fields as today; private `KeyRingFile`, `fresh_keypair`): `generate(kid)`, `load(path)` (unix
mode check unchanged: a world-readable file is refused), `from_json`, `to_json`, `rotate(&mut self, kid)`, `verifying_only()`; identity
mints `mint_identity`, `mint_identity_with`, `mint_identity_with_purpose`, `mint_probe_identity`, `mint_lifecycle_identity`, and
`#[doc(hidden)] mint_identity_with_other_typ`; plus the broker's three hooks, all `#[doc(hidden)] pub`: `sign<T: Serialize>(&self, claims:
&T) -> anyhow::Result<String>`, `expiry_secs(ttl: Duration) -> anyhow::Result<i64>` (associated fn) and `decoding_key(&self, token)`
(the same lookup as `VerifyingKeyRing::decoding_key`, from the raw key bytes, no clone). Every signing path is byte-identical to today's.
Broker-only mints (`mint*` for broker, tunnel, service, user-credential, delegation and secret-admin tokens) are NOT in the SDK.

Crate docs (`lib.rs`, plus `README.md` shown on the crate page): purpose, a verification example (compiled doctest, `mint` required so the
example is `#[cfg(feature = "mint")]`-gated and run with `--all-features`), the feature table, the semver rule of section 10.

## 6. `kubeclaw-channel-sdk` (`crates/channel-sdk`)

Metadata as section 5, `description = "SDK for KubeClaw channel adapters: the coordinator link (connect, register, reconnect)"`. Dependencies:
`kubeclaw-proto = { path = "../proto", version = "0.1.0", default-features = false }` (its re-exported `tonic`/`prost` are used, no second
version), `tokio` (`sync`, `time`, `macros`), `async-stream`, `tracing`; dev: `tokio` (`rt-multi-thread`, `test-util`), `tokio-stream`
(`net`), `tempfile`. `default = []`. The wire is `ChannelService.Session` (`ChannelMsg` out, `CoordinatorMsg` in).

**API** (module `link`, re-exported at the root):
- `pub const CREDENTIAL_HEADER: &str = "x-kubeclaw-channel-credential"`, `INSTANCE_HEADER = "x-kubeclaw-channel-instance"`.
- `pub struct LinkTuning { keep_alive_interval, keep_alive_timeout, keep_alive_while_idle, tcp_keepalive, connect_timeout }` and
  `pub const LINK_TUNING: LinkTuning` = 15 s, 10 s, `true`, 60 s, 10 s (moved from the vehicles with the doc comment about half-open
  paths); `pub fn coordinator_endpoint(addr: &str) -> Result<tonic::transport::Endpoint, tonic::transport::Error>` ("the ONLY place a
  coordinator endpoint is built"). The two pinning tests (`tuning_values_are_the_documented_ones`,
  `endpoint_builder_accepts_a_uri_and_rejects_garbage`) move here and are deleted from the vehicles.
- `pub struct Backoff { initial: Duration, cap: Duration, reset_on_clean_close: bool }`: `Backoff::new(cap)` (initial 500 ms, no reset),
  `.initial(d)`, `.reset_on_clean_close()`. Sequence: sleep `current`, then `current = min(current * 2, cap)`; after a clean stream close with
  reset, `current = initial` and the next sleep is `initial`. Device: `Backoff::new(5 s).reset_on_clean_close()`; webhook: `Backoff::new(30 s)`.
- `pub struct LinkConfig { coordinator_addr, credential_file: PathBuf, register: Register, instance_header: Option<String>, backoff }` with a
  builder (`LinkConfig::new(addr, credential_file, register)`, `.instance_header(id)`, `.backoff(b)`). The credential header is always sent
  (value: the file's trimmed contents, read on EVERY attempt so a rotation needs no rebuild; an unreadable file is an attempt error). The
  instance header is sent only when set (the ported vehicles do not set it, preserving today's behaviour).
- `pub struct LinkSender` (`Clone`): `async fn send(&self, msg: ChannelMsg) -> Result<(), SendError>`, `async fn send_inbound(&self, inbound:
  Inbound)` (wraps in `channel_msg::Payload::Inbound`), `try_send(..)` for the webhook's non-blocking route. Backed by an `mpsc` channel of 256.
- `pub struct ChannelLink`: `ChannelLink::new(cfg) -> (ChannelLink, LinkSender)` creates the channel; the SDK owns the receiver in an
  `Arc<tokio::sync::Mutex<mpsc::Receiver<ChannelMsg>>>` that survives reconnects (messages queued while disconnected are sent on the next
  session; at most one in flight can be lost with a dropped stream, as today). `async fn run<F, Fut>(self, on_msg: F) -> !` where
  `F: FnMut(CoordinatorMsg) -> Fut`, `Fut: Future<Output = ()>`: connect, send `Register` as the FIRST frame of every session, then forward
  outbox frames, calling `on_msg` for every received `CoordinatorMsg` (the dispatch callback; it is awaited before the next read). A session
  ends `Ok` on a clean server close and `Err` on any transport or status error (logged with `tracing::warn!("coordinator link dropped,
  reconnecting")`); the loop applies `Backoff` and reconnects forever. `pub fn spawn(self, on_msg) -> JoinHandle<()>` is `tokio::spawn(run)`.
- Frame helpers `frames::register(Register) -> ChannelMsg` and `frames::inbound(Inbound) -> ChannelMsg`.

Out (documented in the crate docs): acks and redelivery (`Features.acks`; the pointer is `reference/channel-http`'s handling and guide section
3 "Durable delivery"), attach/resume, rate limiting, jitter, listener TLS (tonic endpoint with TLS is the adapter's `https://` address and its
own roots; the SDK builds the plain endpoint like the vehicles). The crate docs carry a compiled example (no network) building a `LinkConfig`.

## 7. The broker refactor (`crates/broker`)

`crates/broker/Cargo.toml` gains `kubeclaw-capability-sdk = { path = "../capability-sdk", features = ["mint"] }` (no `version`: the crate is
`publish = false`). `base64`, `ed25519-dalek`, `jsonwebtoken`, `rand`, `sha2`, `uuid` stay (broker-only mints and verifiers use them).

**Moves out of `token.rs` (verbatim, with their tests where the test needs only SDK items):** the six constants of section 5, `GroupClaim`,
`PrincipalClaims`, `IdentityTokenClaims`, `double_option`, `IdentityClaims`, `VerifyingKeyRing` (struct, `to_jwks`, `verify_identity`),
`KeyRing`'s struct, `KeyRingFile`, `fresh_keypair`, `generate`, `to_json`, `from_json`, `load`, `rotate`, `verifying_only`, the identity mints,
`mint_probe_identity`, `mint_lifecycle_identity`, `mint_identity_with_other_typ`, `expiry_secs`, `sign`, `decoding_key`. **Stays:** `Claims`,
`ServicePosition`, `SvcSecret`, `SvcDescriptor`, `DelegationMode`, `DelegationClaims` and its wire struct, `SecretAdminClaims`,
`secret_admin_op_hash`, `IDENTITY_CLAIMS_TOO_LARGE`, `IdentityClaimsTooLarge`, `within_token_budget` (coordinator-side budget, not an author
concern), `TYP_BROKER`, `TYP_TUNNEL`, `TYP_DELEGATION`, `TYP_SECRET_ADMIN`, `GATEWAY_AUDIENCE`, `BROKER_INTERNAL_AUDIENCE`, the TTL and limit
constants, `check_service_descriptors`, `check_delegation_shape`, the secret-admin lifetime constants.

**Newtype.** In `token.rs`:

```rust
#[derive(Debug, Clone)]
pub struct KeyRing(kubeclaw_capability_sdk::KeyRing);
impl std::ops::Deref for KeyRing { type Target = kubeclaw_capability_sdk::KeyRing; fn deref(&self) -> &Self::Target { &self.0 } }
impl std::ops::DerefMut for KeyRing { fn deref_mut(&mut self) -> &mut Self::Target { &mut self.0 } }
```

Thin forwarders on the newtype, because associated functions are not found through `Deref` and must return the broker type: `generate`,
`from_json`, `load` (each `Self(sdk::KeyRing::..)`). Methods called through `Deref` (`to_json`, `rotate` via `DerefMut`, `verifying_only`,
`mint_identity*`, `mint_probe_identity`, `mint_lifecycle_identity`) need no forwarder. The broker-specific inherent methods keep their
bodies, with `self.sign`, `Self::expiry_secs` and `self.decoding_key` resolving to the SDK's hidden items: `mint`, `mint_until`,
`mint_with_services`, `mint_with_services_until`, `mint_user_credentials`, `mint_services_signed`, `mint_tunnel`, `mint_delegation`,
`mint_secret_admin`, `verify`, `verify_tunnel`, `verify_delegation`, `verify_delegation_with_exp`, and (`#[cfg(feature = "test-support")]
#[doc(hidden)]`) `sign_claims_unchecked_for_tests`. `Self::expiry_secs(..)` becomes `kubeclaw_capability_sdk::KeyRing::expiry_secs(..)`.

**Re-exports under the old paths.** `crates/broker/src/token.rs` has `pub use kubeclaw_capability_sdk::{GroupClaim, IdentityClaims,
PrincipalClaims, VerifyingKeyRing, LIFECYCLE_PURPOSE, LIFECYCLE_SUBJECT, PROBE_PURPOSE, PROBE_SUBJECT, TASK_EVENT_PURPOSE, TYP_IDENTITY};`
and `crates/broker/src/lib.rs`'s `pub use token::{..}` list is unchanged (it re-exports the same names; `KeyRing` is now the newtype), so
`kubeclaw_broker::X` and `kubeclaw_broker::token::X` both resolve for every moved name. `IdentityTokenClaims` is imported from the SDK by the
broker's own signers (`mint_secret_admin` etc. do not use it). No coordinator, e2e or other call site changes except the trait imports below.

**Extension trait.** `pub trait SecretAdminVerify { fn verify_secret_admin(&self, token: &str) -> anyhow::Result<SecretAdminClaims>; fn
verify_secret_admin_at(&self, token: &str, now: i64) -> anyhow::Result<SecretAdminClaims>; }` implemented for `VerifyingKeyRing` in
`token.rs`, bodies unchanged except that the inline kid and key lookup becomes `self.decoding_key(token)?` (same three error texts, same
order: header decode, `no kid header`, `unknown signing key id`, `key ... is invalid`). Exported as `kubeclaw_broker::SecretAdminVerify` and
`kubeclaw_broker::token::SecretAdminVerify`. Imports added at the users (and only there): `crates/broker/src/internal.rs`,
`crates/broker/src/token.rs` (its tests), `crates/broker/tests/internal.rs`, `crates/coordinator/src/secrets/writer.rs` (code and its test
module). The compiler lists any other.

**Wire safety.**
1. **Golden tokens, captured first (plan T1 step 1) from the PRE-move code.** A test in the unmodified `token.rs` test module (it can call
   the private `sign`) builds `KeyRing::from_json(<fixed seed JSON>)` (kid `golden-1`, a fixed 32-byte seed, base64url, one verifying key),
   signs with a FIXED header (the ring's `kid`) and FIXED `exp` (4102444800): (a) an `IdentityTokenClaims` with every optional member set,
   (b) one with only `purpose = "probe"`, and (c) `mint_until("w", "p", &[CredentialId("c1")], 4102444800)` (a broker token; no clock). Ed25519
   is deterministic, so the three strings are fixed. They are pasted as literals, together with the seed JSON, into a constants file
   `crates/broker/tests/golden/mod.rs` and the capturing test is kept as an assertion (`token == GOLDEN_*`) in `crates/broker/tests/
   token_golden.rs`, which after the move signs through `kubeclaw_capability_sdk::IdentityTokenClaims` and the hidden `sign`. The same literals
   are copied into the SDK's `tests/golden.rs` (feature `mint`), which asserts `verify_identity(token, aud)` returns the expected
   `IdentityClaims` and that re-signing produces the bytes. (`mint_identity` uses `SystemTime::now`, so only direct signing is byte-pinned.)
2. The existing `/keys` JSON vector tests and `keys_jwks_..._after_rotation` in `proxy.rs`, the JWKS pinned vector
   (`jwks_pinned_vector_two_keys_in_kid_order`) and the guide's `the_guides_pinned_vector_verifies_and_is_reproducible` and
   `the_guides_claim_table_lists_exactly_the_serialized_identity_claims` keep passing unchanged in substance; the last three move to the SDK's
   `tests/identity.rs` (feature `mint`) because they need only SDK items, and `e2e/tests/docs_issues_91_117.rs` (line 155) is updated to read
   `crates/capability-sdk/tests/identity.rs`.
3. **Parity tests live in the broker crate's tests** (`crates/broker/tests/sdk_parity.rs`): a token minted by every broker-minted flavour
   (`mint`, `mint_tunnel`, `mint_delegation`, `mint_secret_admin`, identity) is passed as a STRING to the SDK `verify_identity`; only identity
   tokens verify, each other `typ` fails with the typ text, and the SDK's `verify_identity` errors equal the broker-side strings for: unknown
   kid, expired, wrong audience, wrong typ, tampered payload. No SDK-to-broker dev-dependency exists, so no cycle.
4. The rest of the 103 `token.rs` tests are partitioned by compilation: a test stays in the broker if it uses any broker-only item and
   moves to the SDK (`tests/keyring.rs`, `tests/identity.rs`) if it compiles with SDK items only; none is deleted or weakened.

**Other broker files.** `proxy.rs` (`use crate::token::{Claims, KeyRing, VerifyingKeyRing}`) is unchanged; `AppState.keyring` is the newtype.
`deploy/base/broker.yaml` (line 59) and `e2e/manifests/channel-web.yaml` (line 132) comments naming `crates/broker/src/token.rs` for
`KeyRing::load`/`KeyRing::mint` are updated (the first now names the SDK). `crates/coordinator/Cargo.toml` needs no change (it reaches the
types through the broker).

## 8. Harness changes (`conformance/capability`)

`Cargo.toml`: `kubeclaw-broker` is replaced by `kubeclaw-capability-sdk = { path = "../../crates/capability-sdk", version = "0.1.0",
features = ["mint"] }`; the dev-dependency becomes `kubeclaw-coordinator = { path = "../../crates/coordinator" }` (path only: cargo strips a
path-only dev-dependency when packaging, so the crate resolves from a registry overlay; if cargo 1.98.1 refuses, the fallback is moving
`tests/parity.rs` into `crates/coordinator/tests/capability_harness_parity.rs`, decided by the packaging run in plan T4); `kubeclaw-proto`
stays a versioned dev-dependency; `rust-version.workspace = true`. Source: `src/keys.rs` (`use kubeclaw_capability_sdk::{KeyRing,
VerifyingKeyRing}`, `PrincipalClaims`, `TASK_EVENT_PURPOSE`), `src/main.rs` (`KeyRing`), `src/checks.rs` (line 838), `tests/common/mod.rs`:
`kubeclaw_broker::` becomes `kubeclaw_capability_sdk::`. `SharedRing` is `Arc<Mutex<kubeclaw_capability_sdk::KeyRing>>` (a public type
change, before the first tag). The harness no longer links the broker (no kube/rustls graph in the static kit). No check changes: the same
tokens, the same `/keys` and `/keys.jwks` shapes. `conformance/channel` changes only metadata (`rust-version.workspace`).

## 9. Ports

Each port keeps the vehicle's behaviour, tests and env contract; only protocol or verification plumbing is replaced.
- `reference/capability-echo` and `reference/capability-summarise`: `kubeclaw-broker` is replaced by `kubeclaw-capability-sdk = { path =
  "../../crates/capability-sdk", features = ["fetch"] }` and a `[dev-dependencies]` entry with `features = ["mint"]`. `AppState.keys:
  RwLock<VerifyingKeyRing>` plus `http` and `broker_url` fields become a `KeyClient`; `fetch_keys`, `fetch_keys_at_startup`,
  `verify_with_refresh` and `bearer_token` are deleted in favour of `KeyClient::connect`, `verify_with_refresh` and `bearer_token(&str)`;
  `IdentityClaims`, the purpose constants, and (tests) `GroupClaim`, `PrincipalClaims`, `KeyRing` come from the SDK. The vehicles' tests that
  covered these functions are kept where they test the vehicle, and the generic ones (bearer extraction, refresh once) move to the SDK.
  The module docs and Cargo comment ("path-deps on kubeclaw-broker ... exact same code the broker itself signs with") are rewritten.
- `reference/capability-external` and `reference/capability-auth-proxy`: verification only. The dependency becomes
  `kubeclaw-capability-sdk` WITHOUT features (the HTTP-free core: they keep their own `fetch_keys`, deserializing `VerifyingKeyRing`), the
  imports change (`VerifyingKeyRing`, `LIFECYCLE_PURPOSE`, `TASK_EVENT_PURPOSE`, `PrincipalClaims`), and tests get the `mint` dev-dependency.
  The auth-proxy's integration test (`tests/proxy_integration.rs`) uses the SDK `KeyRing`. Neither dependency on `kubeclaw-broker` remains.
- `reference/channel-webhook`: `LinkTuning`, `coordinator_endpoint`, `connect_once`, `run_channel_link` and `link_tuning_tests` are deleted;
  `main` builds `LinkConfig::new(addr, credential_file, register)` with `Backoff::new(30 s)` and runs `ChannelLink::spawn(|msg| dispatch(msg))`;
  `AppState.outbox_tx` becomes a `LinkSender` and the handler calls `try_send`/`send_inbound` with the same `Inbound`. Config, route, size
  ceiling and body-forwarding are untouched.
- `reference/channel-device`: the same, with `Backoff::new(5 s).reset_on_clean_close()`; `Replies` stays the vehicle's; its outbox is a
  `LinkSender` carrying `ChannelMsg`. One timing difference (accepted, documented in the commit): the first failed attempt now waits 500 ms,
  not 1 s, and the sequence is 500/1000/2000/4000/5000 ms.
- Both channel vehicles add `kubeclaw-channel-sdk = { path = "../../crates/channel-sdk" }` and keep `kubeclaw-proto` for their frame types;
  `async-stream` and the `tonic` metadata imports leave their dependency lists if unused. `reference/channel-local` is untouched.

## 10. Versioning policy (verbatim texts)

**Guide section 17, replacing "State today" and "Compatibility"** (`docs/channel-adapter-guide.md`):

> **State today: no release has been tagged.** The repository has no `v0.1.0` tag (the tags it has, `credential-istio-complete`,
> `credential-migration-complete` and `split-baseline`, are internal milestone markers, not releases). The first release, `0.1.0`, is prepared:
> `CHANGELOG.md` has its `[0.1.0]` section, every published crate carries version `0.1.0`, and `scripts/release.sh 0.1.0` (a dry run) packages
> and builds everything. Tagging and publishing it (`scripts/release.sh 0.1.0 --publish`) is the maintainer's act and has not happened. **Pin a
> commit with `rev = "<sha>"` until it does**; from then on pin the tag.
>
> **Compatibility (the policy for tagged releases).** One tag `vX.Y.Z` is the version of every published artifact: `kubeclaw-proto` (the
> channel protocol and the JSON Schemas), the two SDK crates (`kubeclaw-capability-sdk`, `kubeclaw-channel-sdk`) and the two conformance
> harnesses. Nothing is published to crates.io: consume a tag with `git = ..., tag = "vX.Y.Z"`. While the version is `0.x`, an additive change
> ships as a patch release (`0.1.y`); anything that breaks an existing consumer bumps the minor and is listed under "Changed" in
> `CHANGELOG.md`. What "breaking" means depends on the artifact. **Wire protocol** (`channel.proto`, `Register.features`): a removed or
> renumbered field, a changed meaning, or a new harness check that fails an adapter that passed the previous release's checks. **SDK crates**:
> a removed or changed public Rust item (type, function, field, trait, feature name, or an MSRV raise); items marked `#[doc(hidden)]` are
> not public API. **Capability and tool contracts** (identity-token claims, hook argument and result schemas, manifest schemas): the same
> rule applies on a best-effort basis, and no further. The token claims and the hooks are covered by the capability harness and the SDK's
> schema tests; the tool and manifest contracts have no harness coverage that guarantees it, so read `CHANGELOG.md` before upgrading. A
> coordinator built from tag `vX.Y.Z` accepts adapters and capabilities built against any `v0.Y.*` with the same minor. Optional behaviour is
> negotiated through `Register.features`; adapters and capabilities must ignore unknown fields, frames, `oneof` variants, claims and enum
> values.

**README "Versioning" paragraph** (replacing the current one, and the sentence above the table that says "the `kubeclaw-proto` crate in this
repository declares version `0.1.0` and no tag exists yet" keeps its facts):

> **Versioning.** One tag versions every published artifact: `kubeclaw-proto`, `kubeclaw-capability-sdk`, `kubeclaw-channel-sdk` and the two
> conformance harnesses. No release has been tagged yet: the tags that exist (`credential-istio-complete`, `credential-migration-complete`,
> `split-baseline`) are milestone markers. `0.1.0` is prepared (`CHANGELOG.md` `[0.1.0]`, `scripts/release.sh 0.1.0` dry run); tagging it is
> the maintainer's act. Until then, satellites pin a commit; the policy, what counts as a breaking change per artifact, the tag scheme
> (`vX.Y.Z`) and how to move from `rev =` to `tag =` are in `docs/channel-adapter-guide.md` section 17.

**New guide section 17 subsection "Moving from `rev =` to `tag =`"**: replace `rev = "<sha>"` by `tag = "v0.1.0"` in every
`kubeclaw-*` git dependency (all of them from the same repository and the same tag, because one tag versions them together; Cargo resolves
each crate by package name inside the workspace); drop `default-features = false` only if you want the schema validators; move a hand-rolled
`VerifyingKeyRing` copy or `jsonwebtoken` verification onto `kubeclaw-capability-sdk` (core features) and a hand-rolled coordinator link
onto `kubeclaw-channel-sdk`; replace `cargo install --rev` of the harness by `--tag` or the released binary; run the harness against the
new tag; the table row's "Core pin" becomes the tag.

## 11. Release and packaging

- `Cargo.toml` `[workspace.package]`: `rust-version = "1.98.1"`. The five publishable crates (`kubeclaw-proto`, `kubeclaw-capability-sdk`,
  `kubeclaw-channel-sdk`, `kubeclaw-conformance-channel`, `kubeclaw-conformance-capability`) carry `rust-version.workspace = true`,
  `license.workspace`, `repository.workspace` and a `description`; both new crates get theirs (section 5, 6).
- `scripts/check-packaging.sh`: the header comment and the "conformance is deliberately not packaged" text are rewritten ("packages every
  publishable crate together; a registry is not needed because cargo resolves the packaged set against a local overlay"). New steps:
  (1) a metadata check over the five crates: `cargo metadata` fields `description`, `license`, `repository`, `rust-version` non-empty for
  each (plus the existing `warning: manifest has no` check); (2) ONE `cargo package -p kubeclaw-proto -p kubeclaw-capability-sdk -p
  kubeclaw-channel-sdk -p kubeclaw-conformance-channel -p kubeclaw-conformance-capability --allow-dirty` run (cargo 1.98.1 verifies each
  against the others without a registry); (3) the five `.crate` files exist under `target/package/`; (4) out-of-tree consumers built from the
  UNPACKED crates: proto (as today, with the `jsonschema` absence check), the capability SDK (core only: build, `cargo tree` has no
  `reqwest`/`ed25519-dalek`; then with `features = ["fetch"]` and `["mint"]` building a program that verifies a minted token), the channel
  SDK (builds a `LinkConfig`, `cargo tree` has one `tonic`); (5) the capability harness binary builds from its unpacked crate (this proves
  it needs neither broker nor coordinator). **Pinned fallback**: if the multi-package run fails to resolve between the packaged crates, the
  script runs `cargo package --no-verify -p <each>` and builds the consumers against the unpacked paths (with `[patch]`-free path
  dependencies between the unpacked directories); the choice is made once, in plan T4, by running it, and the script contains only the
  chosen path, with the failure and reason recorded in the commit message and the plan.
- `scripts/release.sh`: the `cargo test` line covers the SDKs (`cargo test -p kubeclaw-proto -p kubeclaw-capability-sdk -p
  kubeclaw-channel-sdk -p kubeclaw-conformance-channel -p kubeclaw-conformance-capability --all-features`); the summary
  `print_publish_commands` text names the five artifacts that the tag versions and ends with "tag, push the tag, forgejo release with
  both kits, images; no registry"; `check_versions` is unchanged (it already covers the new crates through `version.workspace` and the
  version literals on path dependencies). `--publish` is unchanged in kind and is never run by this cycle.
- `scripts/tests/release_test.sh`: `make_case` gains stubs `crates/capability-sdk/Cargo.toml` and `crates/channel-sdk/Cargo.toml` (publishable,
  `version.workspace = true`; the channel SDK with a versioned proto path dependency), and `conformance/capability/Cargo.toml` with a
  versioned path dependency on the capability SDK; new asserts: a mismatched version literal on the SDK dependency aborts with that path,
  the dry run's cargo log contains `kubeclaw-capability-sdk`, and no outward action occurs (the existing `outward` check).
- `scripts/verify-consumer.sh` is unchanged (it fetches `kubeclaw-proto` by `rev`/`tag`); its header gains one sentence that the other
  crates come from the same tag.
- `e2e/images.Dockerfile` needs no change (it copies `crates`, `reference`, `conformance` whole). The `reference/capability-*/Dockerfile`
  header comments that say "path-depends on kubeclaw-broker" are rewritten. `Cargo.lock` and `e2e/Cargo.lock` gain the two crates.
- `scripts/ci.sh`: no new job (`test-core` is `--workspace`, so both SDKs and their doctests run; features unify across the workspace, so the
  `fetch` and `mint` code compiles there). The SDK crate's own gated tests are run in isolation by `cargo test -p kubeclaw-capability-sdk
  --all-features`, added to the `test-core` job as a second `run` line.

**Erratum (plan T4, run with cargo 1.98.1).** The multi-package `cargo package -p kubeclaw-proto -p kubeclaw-capability-sdk -p kubeclaw-channel-sdk
-p kubeclaw-conformance-channel -p kubeclaw-conformance-capability --allow-dirty` resolves the packaged set against its local overlay and verifies all
five, and the path-only `kubeclaw-coordinator` dev-dependency of the capability harness is accepted (stripped from the packaged manifest). No fallback
was needed: `check-packaging.sh` contains only the multi-package path. The consumers resolve the unpacked crates through a per-consumer
`[patch.crates-io]` (the unpacked SDK manifests name `kubeclaw-proto`/`kubeclaw-capability-sdk` by version only). `kubeclaw-proto` and
`kubeclaw-conformance-channel` gained `rust-version.workspace = true`.

## 12. CHANGELOG restructure

The header paragraph becomes: "All notable changes to the published KubeClaw artifacts (`kubeclaw-proto`, `kubeclaw-capability-sdk`,
`kubeclaw-channel-sdk`, `kubeclaw-conformance-channel`, `kubeclaw-conformance-capability`) are recorded here, plus an operator section for the
coordinator. One version covers them all (guide section 17)." `[Unreleased]` is emptied into a short stub (`### Added` none). `[0.1.0]`
(heading date left for the maintainer: the dated heading `## [0.1.0] - 2026-10-15` becomes `## [0.1.0] - unreleased`; `release.sh` greps
only `^## [0.1.0]`) is rewritten into:
1. "Not tagged yet" sentence (updated: prepared; the date is set when the maintainer tags);
2. `### Consumers: contract, harnesses, SDKs` : the channel contract and `kubeclaw-proto`; the two conformance harnesses; the capability SDK
   (claims, verification, hooks, `fetch`, `mint`); the channel SDK; the versioning policy; the proto additions since the 2026-10-15 heading,
   each marked additive (thinking and roster frames, tool events, activity, `inbound_consumed_secret`, ...: taken from the current
   `[Unreleased]` and `[0.1.0]` entries that mention proto, harness checks or schemas, copied not invented);
3. `### Operator changes`: the current `[Unreleased]` coordinator, broker, store and deploy entries (one bullet per programme feature, as
   today), plus the old `[0.1.0]` operator bullets, under the same wording; nothing is dropped.
`release.sh` extracts the whole `[0.1.0]` section as the release notes, so the notes lead with the consumer content.

## 13. Docs to update (T4)

- `docs/channel-adapter-guide.md` section 17 (sections 10 above, plus a pointer to the channel SDK), section 18 (a paragraph: "The channel SDK
  runs the coordinator link; `reference/channel-webhook` and `channel-device` use it and are the examples; the other vehicles are
  hand-rolled"; the env table says the SDK sends the credential header always and the instance header only when configured).
- `docs/capability-author-guide.md`: 5b (the SDK is the verified pattern: `bearer_token`, `KeyClient::verify_with_refresh`,
  `verify_identity`; the paths `crates/broker/src/token.rs` become `crates/capability-sdk/src/...`; the pinned-vector sentence names the SDK
  test; a new "Verifying with a stock JOSE library (TypeScript)" block) and 5l (the harness crate depends on the SDK, not the broker; one
  sentence on packaging) and 5m (the lifecycle hook types `LifecycleArgs`, `verify_lifecycle` as the fence helper, `verify_identity` still
  accepts any purpose). The JOSE block, verbatim:

  ```ts
  import { createRemoteJWKSet, jwtVerify } from "jose";
  const jwks = createRemoteJWKSet(new URL(`${process.env.KUBECLAW_BROKER_URL}/keys.jwks`));
  export async function verifyIdentity(token: string, capabilityName: string) {
    const { payload } = await jwtVerify(token, jwks, { audience: capabilityName, algorithms: ["EdDSA"], clockTolerance: 0 });
    if (payload.typ !== "identity") throw new Error("not an identity token");
    return payload; // sub, channel_instance, conversation_ref, purpose, ... (the claims table above)
  }
  ```
  with the notes: the remote set refetches on an unknown `kid` (jose's cooldown applies), tool Jobs pass `tool:<name>` as the audience, a
  `purpose` claim must be fenced by the caller.
- `docs/capability-server-guide.md`: a short "Use the SDK" pointer in the verification step (a Rust author depends on
  `kubeclaw-capability-sdk` with `features = ["fetch"]`, a TS author uses the JOSE block) and the example list.
- `docs/tool-author-guide.md`: the one versioning mention (if it names the contract version, it points at guide section 17 for the single
  policy; if there is none, no edit; the plan's step greps `version` and `tag` first).
- `README.md`: the Components table (`crates/capability-sdk`, `crates/channel-sdk` rows; the harness row now says SDK-based), the Versioning
  paragraph (section 10), the sentence above the ecosystem table, the Documentation map `CHANGELOG.md` row ("Changes to the published
  artifacts: contract, harnesses, SDKs"). Per-crate `README.md` in both SDK crates (shown by `readme` in the manifest) and rustdoc
  (`#![warn(missing_docs)]` for the public API).
- `docs/PROJECT-STATE.md`: a "Extension SDK" entry (what is built, what is not, the maintainer item), the file-map row (`Token
  minting/verification` now `crates/broker/src/token.rs` and `crates/capability-sdk`), risks 429-433 (section 15). `docs/INSTALL.md` line
  2890 (`KeyRingFile` lives in `crates/capability-sdk/src/keyring.rs`). `docs/DOC-TESTS.md` row for `docs_ecosystem.rs`.
- `docs/scenario-gaps.md`: the row text of section 16.
- The doc test `e2e/tests/docs_ecosystem.rs` (and `e2e/gate/no-cluster.txt`, `e2e/gate/baseline-durations.txt` lines) per section 14.

## 14. Tests

**Unit (SDK crates, in-crate and `tests/`).** Capability SDK: `verify_identity` against SDK-minted tokens (valid; wrong `aud`; expired;
unknown kid; no kid header; wrong `typ` via `mint_identity_with_other_typ`; tampered payload; purposes: `verify_call` refuses a probe token,
`verify_probe`, `verify_lifecycle`, `verify_task_event` accept only their own); `from_public_keys` equals `verifying_only`; `to_jwks`
pinned vector and `/keys` JSON shape (moved tests); `KeyRing` JSON round trip, rotation, `load` mode refusal and group-readable acceptance
(moved); `bearer_token` cases (moved from the vehicles); `KeyClient` against a local `axum` `/keys` server: `connect` retries until up,
`verify_with_refresh` refreshes once on an unknown kid after rotation, does not loop on a bad token, keeps the stale cache when the refresh
fails; golden tokens (D16); every hook type: minimal and maximal sample validate against `kubeclaw_proto::validate(SchemaKind::..)` and
round-trip, plus a negative per closed enum; doc tests. Channel SDK: `LINK_TUNING` and `coordinator_endpoint` pins (moved); `Backoff` sequence
(500, 1000, ..., cap; reset after a clean close when enabled, not otherwise; `tokio::time::pause`); `ChannelLink` against an in-process tonic
`ChannelService` server: `Register` is the first frame of every session, the credential header carries the file's CURRENT contents on each
reconnect (rewrite the file between sessions), the instance header only when set, frames queued while disconnected arrive after the
reconnect (outbox survives), `on_msg` receives server frames, a clean close resets the backoff only when configured.

**Integration (workspace).** (1) Broker: `token_golden.rs`, `sdk_parity.rs`, and every moved or remaining `token.rs` test green; the whole
broker and coordinator suites compile and pass unchanged (`scripts/ci.sh test-core`, `test-coordinator-lib`, `test-coordinator-it`).
(2) The capability harness runs against the ported vehicles: `conformance/capability/tests/reference_capability.rs` (capability-echo, all
checks), `tests/nonconforming_stub.rs`, `tests/parity.rs` (coordinator MCP client), and a new `tests/reference_summarise.rs` only if the
harness can drive summarise without a gateway (the plan checks first; otherwise the unit and e2e coverage stands). The auth-proxy and external
vehicles keep their own integration tests (`reference/capability-auth-proxy/tests/proxy_integration.rs`, in-crate tests). (3) The channel
harness runs against the ported vehicles: `conformance/channel/tests/device_adapter.rs` (unchanged, now through the SDK), and a new
`conformance/channel/tests/webhook_adapter.rs` modelled on it with `Scheme::SignedWebhook` IF the suite's trigger contract fits
`POST /webhook` (the plan reads guide section 9 "Scheme" and the suite first); if it does not, the webhook's coverage is the SDK link test
plus its own unit tests and the cluster test `e2e/tests/signed_webhook.rs`, and the plan records that. (4) `scripts/check-packaging.sh`
(section 11) and `scripts/tests/release_test.sh`. (5) Doc tests: `docs_ecosystem.rs`, under `e2e/tests/`, no cluster, in `no-cluster.txt`:
the README ecosystem table parses (header row, then every row has a non-empty Repository, Core pin and "Contract and status" cell and a
`https://` remote or the literal `local only`); the pinned JOSE block exists verbatim in guide 5b (whitespace-normalised) and every JWKS
field its text relies on (`kid`, `x`, `crv`, `kty`) appears in the broker's JWKS test source (`crates/broker/src/proxy.rs`, test
`keys_jwks_serves_the_same_ring_as_keys_including_after_rotation`, and the SDK pinned vector); the policy sentences (section 10) and the
"Moving from `rev =` to `tag =`" heading exist; the scenario-gaps row and CHANGELOG headings (`[0.1.0]` with `### Consumers` and `### Operator
changes`) exist; `docs_issues_91_117.rs` is updated for the moved vector tests.

**e2e (affected tier).** The ported vehicles run in the cluster gate: capability-echo and -summarise (`capability`, `capability_conformance`,
`structured_approvals`, `hook_extensions`, `guard_hooks`, ...), -external (`capability_credentials`, `capability_health`, `workload_identity`),
-auth-proxy (`capability_auth_proxy`, `capability_upstream`), channel-webhook (`signed_webhook`), channel-device (`device_identity`,
`conversation_context`, `group_policy`). Because `Cargo.toml`, `Cargo.lock`, `crates/capability-sdk/*`, `crates/channel-sdk/*` and
`crates/broker/*` change, `e2e/gate.sh --tier affected` selects `@full`: the end-of-cycle gate is the full gate (the unmapped new crate
paths fall to `@full` by the map's header rule; the plan adds rows `crates/capability-sdk/*` and `crates/channel-sdk/*` to
`e2e/gate/affected.map` as `@full` only if `gate_selection.rs` requires explicit rows).

## 15. Residual risks (PROJECT-STATE 429-433)

429. The SDK exposes `anyhow::Result` and, through `VerifyingKeyRing::decoding_key`, a `jsonwebtoken` 9 type: a `jsonwebtoken` major bump is
a breaking SDK change, and typed errors are a later (breaking) refinement.
430. The hook types are validated against the proto schemas and by round trip only; no ported vehicle consumes them, so a mismatch between
the schema and what the coordinator really sends is caught only by the schema tests that already pin the coordinator side.
431. The channel SDK has no jitter (a fleet of adapters restarting together reconnects in lockstep) and no ack, redelivery or attach
machinery; adapters needing them stay hand-rolled (`channel-http`, Signal). The device vehicle's first reconnect delay changed from 1 s to 500 ms.
432. Nothing is published: the artifacts are consumable only by git tag after the maintainer's release; until then satellites pin a commit
and every statement that says "pin a tag" is conditional. The `mint` feature is public API that authors are told they do not need.
433. Tool and manifest JSON contracts have no harness coverage, so the 0.x "best effort" rule for them is a promise, not a check.

## 16. Scenario-gaps row

Row text (replacing the current "Extension ecosystem (release tags, SDK)" row; status stays `partial`):

> | Extension ecosystem (release tags, SDK) | partial | `kubeclaw-capability-sdk` (identity claims and verification, hook types, optional key fetcher
> and minting ring) and `kubeclaw-channel-sdk` (`ChannelLink`) exist and are used by the ported reference vehicles; one versioning policy covers
> proto, both SDKs and both harnesses (guide section 17); `scripts/release.sh 0.1.0` dry-runs the whole release (packaging of five crates,
> consumers, both conformance kits, notes) and `CHANGELOG.md` `[0.1.0]` is ready. Remaining: **tag and publish v0.1.0** (the maintainer's release
> act, `scripts/release.sh 0.1.0 --publish`). The user flips the row to `present` on tagging. |

## 17. Differences from the decision log (for the record)

- r2 item 3 lists no jitter while E5' says "backoff and jitter": jitter is omitted (the vehicles have none; deterministic backoff is pinned).
- `LINK_TUNING` is in all adapters, not only the two ported; the others (`channel-web`, `-matrix`, `-irc`) keep their copies.
- The vehicles send only the credential header today (the guide's table says the instance header too); the SDK sends the instance header only
  when configured, so behaviour is preserved.
- `decoding_key` is also a `#[doc(hidden)]` method on the minting `KeyRing`, a third hidden item besides `sign` and `expiry_secs`, so the
  broker's `verify*` do not clone the ring per call.
- `within_token_budget` and `IdentityClaimsTooLarge` stay in the broker (coordinator-side), although they relate to identity tokens.

## 18. Errata: review fixes before the first tag

Changes made after review, while no tag exists. The SDK items below become a semver promise at the (maintainer-made) `v0.1.0` tag, so
the shapes were settled first. Where this section and an earlier one disagree, this section wins.

### Capability SDK

- **E1, typed verification errors (section 5).** `VerifyError` (`#[non_exhaustive]`, `Debug + Clone + PartialEq + Eq + Display + Error`) is
  the error of `VerifyingKeyRing::decoding_key`, `verify_identity`, `verify_call`, `verify_probe`, `verify_lifecycle`,
  `verify_task_event`, the new `verify_purpose` and of the minting ring's `decoding_key`; they no longer return `anyhow::Result`
  (`?` into `anyhow` still works). Variants: `Malformed(String)`, `MissingKid`, `UnknownKid(String)`, `InvalidKey { kid, reason }`,
  `WrongAlgorithm(String)`, `Signature(String)`, `Expired(String)`, `WrongAudience(String)`, `WrongType(String)`,
  `WrongPurpose { expected: Option<String>, found: Option<String> }`. Every `Display` is the text the verifier always produced
  (`unknown signing key id: {kid}`, `token has no kid header`, `InvalidAudience`, `ExpiredSignature`, `InvalidSignature`,
  `token typ '{typ}' is not an identity token`, the three purpose texts).
- **E2, `Purpose` (new).** `#[non_exhaustive] enum Purpose { Probe, Lifecycle, TaskEvent }` with `as_str()`; `VerifyingKeyRing::verify_purpose(token, aud, Purpose)`
  is what `verify_probe`, `verify_lifecycle` and `verify_task_event` now call. `VerifyingKeyRing` also gains `contains_kid` and `is_empty`.
  `IdentityClaims` gains `exp: i64`. `PrincipalClaims` is `#[non_exhaustive]` (build from `Default` and assign fields).
- **E3, `KeyClient` refresh (section 5).** A refresh happens ONLY when verification fails with `VerifyError::UnknownKid`; an expired,
  wrong-audience, wrong-type, wrong-purpose, forged or malformed token never causes a fetch. Refreshes are single-flight (a `tokio`
  mutex; a waiter that finds the `kid` in the ring after acquiring the lock skips the fetch) and rate limited: at least
  `DEFAULT_MIN_REFRESH_INTERVAL` (5 s, `KeyClient::with_min_refresh_interval`) between two refresh fetches, a failed fetch included;
  inside the interval an unknown-`kid` token is refused without a fetch. A fetched EMPTY key set is an error and never replaces the
  cache. Per-token failure logs are `debug`; a failed refresh is a `warn`. The previous behaviour (refresh on any failure, a refresh per
  failing token) is gone, and so are the tests that codified it.
- **E4, `KeyClient::fetch` limits.** Per-request timeout `DEFAULT_FETCH_TIMEOUT` (10 s, `with_fetch_timeout`) and a body cap
  `MAX_KEYS_BODY_BYTES` (1 MiB; checked on `Content-Length` and while streaming). The doc example and the README build a `reqwest::Client`
  with timeouts.
- **E5, strict verify (section 5).** `KeyClient::verify_with_refresh(token, aud)` now has `verify_call` semantics: a token carrying ANY
  `purpose` is refused. New: `verify_purpose_with_refresh(token, aud, Purpose)` and `verify_any_purpose_with_refresh(token, aud)`
  (the old behaviour, documented as unsafe for tool calls unless the handler fences `purpose` itself). Return type everywhere:
  `Result<IdentityClaims, VerifyError>`. `capability-echo` (tools, hooks, session delete) and `capability-summarise` keep their previous
  behaviour by calling `verify_any_purpose_with_refresh`; `capability-external` and `capability-auth-proxy` have their own verifier and
  are unchanged.
- **Erratum (R3b-1).** Superseded by `docs/specs/2026-12-02-v2-sdk-adoption.md`: the last sentence of E5 and the "keep their previous
  behaviour" clause no longer hold. The vehicles no longer keep `verify_any_purpose_with_refresh`, except the auth-proxy (a body-fencing
  proxy): `capability-echo` and `capability-summarise` choose a verifier per request, fail closed, and `capability-external` and
  `capability-auth-proxy` now use `KeyClient`. E5's own text above is history and is not edited.
- **E6, hook types are forward compatible (section 5).** No hook type has `deny_unknown_fields` any more (an unknown field is ignored). Every
  string enum (`TurnKind`, `ToolSource`, `TurnOutcome`, `ToolRecordSource`, `ToolOutcome`, `AttachmentKind`, `RichSource`,
  `TaskStatus`, `LifecycleEvent`) is `#[non_exhaustive]` with an `Unknown` variant (`#[serde(other)]`, serialises as `"unknown"`;
  `ToolRecordSource::Unknown` already existed and now also catches unrecognised values). Every hook struct is `#[non_exhaustive]`;
  `HookResult` derives `Default` and gains `not_handled()`, `Content::text` and `Retain::new` are new. The schemas stay the authority for
  what the coordinator sends; the negative "unknown enum/field" tests became tolerance tests.
- **E7, `KeyRing::load` (section 5).** The mode check keeps the broker's original rule (any "other" bit is refused; owner and
  group bits are not checked, so 0400, 0440 and 0600 load) and its error text now says exactly that ("no \"other\" bit may be
  set"). A stricter "at most 0440" rule was tried in review and reverted by the coordinator: the original check was
  deliberately relaxed from 0o077 to 0o007 so the broker need not run as root, and a hand-made 0600 file must keep loading.
  No ownership check (documented).
- **E8, packaging of tests.** The two tests that read `docs/capability-author-guide.md` moved from `crates/capability-sdk/tests/identity.rs`
  to `crates/broker/tests/sdk_guide_docs.rs`, so the unpacked `.crate`'s tests compile; `scripts/check-packaging.sh` now runs
  `cargo test --no-run --all-features` on both unpacked SDK crates. New `crates/capability-sdk/tests/forgery.rs`: algorithm confusion
  (HS256 with a valid `kid`, HS256 keyed with the public key, `alg: none`), array `aud`, missing `aud`/`exp`, a signature by another key
  under a known `kid`, forged probe/lifecycle/task-event tokens.

### Channel SDK

- **E9, `Backoff` (section 6).** The wait starts over from the initial value after a session that WORKED: the coordinator sent at
  least one frame, or the stream stayed open longer than the cap. This is the default for every user (`reset_on_clean_close` still adds a
  reset after any clean close; the device vehicle keeps it). Behaviour change for the webhook vehicle, which used to climb to 30 s
  and stay there for the life of the process: after one blip on a long-lived link it now reconnects after 500 ms. The doubling uses
  `saturating_mul`; the initial wait is clamped to `Backoff::MIN_WAIT` (50 ms, new public const) ..= the cap, and a cap below 50 ms is raised
  to it (so `initial(ZERO)` cannot busy-loop).
- **E10, loss statement (section 6).** "At most one frame in flight can be lost" was wrong. Frames the transport had already taken from the
  outbox when a session fails are lost, a refused `Register` included. The link now keeps the outbox untouched until the coordinator's first
  frame (`Registered`) arrives on the session (10 s grace for a coordinator that sends none), so a refused or immediately failing session
  loses nothing; a session that fails after its first frame can still lose frames the transport had accepted. At-least-once needs
  `Features.acks` (see `reference/channel-http`). The docs and the test comment say so.
- **E11, shutdown (section 6).** New `ChannelLink::run_until(self, on_msg, shutdown: impl Future<Output = ()>)` (returns `()`) and
  `spawn_until`; `run` keeps `-> !` (it is `run_until` with a never-completing future) and `spawn` is unchanged. The shutdown future is
  polled while waiting for a frame and during the backoff sleep; a handler call already running finishes first. A panic in `on_msg` is not
  caught (documented). The credential-read error now names the file; tokio's `rt` feature is declared; the tonic/prost coupling to
  `kubeclaw-proto` is documented.
- **E12, docs and hygiene.** `#![warn(missing_docs)]` in the channel SDK (all public items documented, `LinkTuning` fields included);
  `LinkSender::channel` is `#[doc(hidden)]` (a test helper); both READMEs say to use `rev = "<sha>"` until the `v0.1.0` tag exists. Tests:
  the reset bound is relative to the no-reset case, fixed sleeps became event waits, `key_client` no longer rebinds a dropped port,
  the key-ring file tests use `tempfile`. `scripts/tests/release_test.sh` asserts each crate name inside the five-artifact sentence.

### Final review fixes

- **E13, `KeyClient` single-flight under a hung broker (amends E3).** The refresh interval is now measured from the END of the last
  attempt (success or failure). The instant is kept in a `std::sync::Mutex` and checked before queuing on the async single-flight
  mutex, so a flood of unknown-`kid` tokens after a recent attempt fails fast without queuing, and checked again once the lock is held,
  so tokens that queued behind a fetch that ran for the full timeout (longer than the interval) return without a second fetch. Before,
  N queued tokens fetched serially (the last waited N x 10 s). Test: a `/keys` that outlasts the fetch timeout, six concurrent unknown-`kid`
  tokens, exactly one hit, all returned within about one timeout.
- **E14, `Backoff` "worked" (amends E9).** A frame alone no longer counts: the session must also have lasted at least `max(initial, 1 s)`,
  or longer than the cap. The coordinator sends `Registered` before its post-attach credential recheck, which can drop the session at
  once; that must not reset the backoff. Unit test: frame then error after 1 ms does not reset; frame then 1.5 s does (the integration
  test holds the session 1.1 s).
- **E15, shutdown during connect (amends E11).** `run_until` races the whole connect and session-open (`connect()` and the `session` call)
  against the shutdown future, so a shutdown during a connect to a coordinator that accepts TCP but never answers returns promptly (test:
  shutdown after 100 ms returns within 2 s). The `run_until` docs say so.
- **E16, test robustness.** `unknown_kid_refreshes_respect_the_minimum_interval` uses a 2 s interval and sleeps 2.1 s for the positive case,
  so a stalled host cannot make the "within the interval" assertions flaky.
