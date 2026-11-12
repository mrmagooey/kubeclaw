# Verdicts for issues #1-#10 (v2 @ e683a1a2)

## #1 Admin API has no machine credential
Verdict: CONFIRMED (suggested-fix is a feature, not a bug)
Severity: medium
Effort: M
Evidence: crates/coordinator/src/auth/mod.rs:34-37 `enum Credentials { Local{..}, Oidc{id_token} }`. admin/mod.rs authenticated_principal (~524) does `state.sessions.lookup(token)` then a user-status DB check; no other token type is consulted. `svc:` tokens never reach it. Only the authenticate handler issues sessions.
Fix: add a long-lived revocable admin API key (hashed, bound to a user principal, same RBAC), or accept K8s SA tokens via the existing TokenReviewer.

## #2 No login throttling on POST /authenticate
Verdict: CONFIRMED
Severity: medium (security-relevant: online password guessing; worse given #7)
Effort: S-M
Evidence: admin/mod.rs ~497 `authenticate` calls `state.authenticator.authenticate(&creds)` and maps any error to bare 401; the only layer on the router is `net::request_timeout_layer` (mod.rs ~306). grep for rate/throttle/lockout in admin/, auth/, net.rs finds only unrelated (admin lockout guard, accept-error backoff). No failure audit either.
Fix: in-memory per-username + per-source-IP limiter with exponential backoff on /authenticate, and audit repeated failures.

## #3 Admin sessions in-memory, fixed 1 h, no refresh/logout
Verdict: CONFIRMED
Severity: low-medium
Effort: S (logout/refresh/sweep) / M (persist)
Evidence: admin/mod.rs:102 `const SESSION_TTL: Duration = Duration::from_secs(3600)`; SessionStore `sessions: RwLock<HashMap<String, Session>>`; doc comment: "tokens live only in this process's memory (lost on restart, invisible to a second coordinator replica) and expired entries are never swept, only skipped on lookup" (an acknowledged `ponytail:` deferral). Route table has only /authenticate, no logout/refresh. Undocumented for API consumers: no INSTALL.md mention of the 1 h TTL (not found by grep of ttl).
Note: disable-time revocation is DB-anchored, so a logout route is the main missing piece; the unswept map is a slow memory growth only.
Fix: add POST /admin/logout (remove entry) and sweep on issue; document TTL/restart behaviour in INSTALL.md; persist later if replicas are added.

## #4 Single OIDC issuer for admin login and every oidc_jwt channel (+ comment)
Verdict: CONFIRMED (all claims incl. comment)
Severity: medium (low if documented)
Effort: M (multi-issuer) / S (doc)
Evidence: config.rs:~184-188 reads single `KUBECLAW_OIDC_ISSUER`, `KUBECLAW_OIDC_AUDIENCE`, `KUBECLAW_BROKER_OIDC_JWKS_URL` (three, as the comment says). bin/kubeclaw-coordinator.rs:~548-560 builds one `OidcVerifier::new(issuer, audience, jwks_url)` from the triple. auth/oidc.rs:~72-77: "nothing in this milestone needs more than one issuer, and the map would be speculative". Admin `Credentials::Oidc` uses the same verifier (auth/mod.rs:99/172 `self.oidc`). deploy/base/coordinator.yaml:~126-131 hard-codes dex issuer, audience "kubeclaw-web", broker JWKS URL. grep of manifest-channel-instance.schema.json for oidc/issuer: no matches, so no per-instance override. INSTALL.md:~238-243 says only that they are optional; the single-issuer/shared-audience constraint is not stated.
Fix: document constraint now; then a list of {issuer,audience,jwks} verifiers selected by `iss`, or per-instance override with install-wide fallback.

## #5 Ceiling roles install-wide, not per type/instance
Verdict: CONFIRMED (known accepted risk, as the issue itself says)
Severity: low
Effort: M
Evidence: crates/policy/src/sql.rs ~136-160: `ceiling_role()` returns fixed `ATTESTED_CEILING_ROLE` / `UNVERIFIED_CEILING_ROLE` ("attested-ceiling"/"unverified-ceiling"). docs/specs/2026-09-29-v2-unverified-ceiling.md:61 "R2. One install-wide cap for every unverified channel type. Per-type caps are future work if needed."
Fix: feature request; optional per-type/instance ceiling role name falling back to the global one. Close as accepted risk or keep as enhancement.

## #6 Adapter gRPC hop and admin API plaintext, no documented mitigation
Verdict: CONFIRMED (security-relevant)
Severity: medium
Effort: S (doc) / L (TLS on listeners)
Evidence: deploy/base/coordinator.yaml:~95-100 binds 0.0.0.0:9000/9001/9002 with no TLS config anywhere; reference/channel-http/src/main.rs:~904 `TonicChannel::from_shared(cfg.coordinator_addr.clone())?.connect()` (http addr). docs/INSTALL.md:1184-1186 TLS section covers only coordinator-to-capability (KUBECLAW_CAPABILITY_CA_BUNDLE); PROJECT-STATE risk 212 likewise (cap-only, "mTLS is G6c"). grep of docs for plaintext/mesh/mTLS finds nothing about channel/admin listeners. Admin passwords, bearer tokens, channel credentials and ID tokens cross the pod network unencrypted.
Fix: document mesh-mTLS / in-pod TLS proxy expectation and record accepted risk now; add optional rustls on the three listeners later.

## #7 Admin API port open to every pod
Verdict: CONFIRMED (security-relevant)
Severity: medium-high (with #2 and #1)
Effort: S
Evidence: deploy/base/coordinator.yaml `coordinator-gateway-ingress`: first ingress rule `- ports: [9000, 9001, 9002]` with no `from` (any source); only 9003 restricted to app=broker. INSTALL.md:570 "restates 9000/9001/9002 (any source, unchanged)". deploy/base/networkpolicy.yaml T1 egress (~line 80-88) allows coordinator only on 9000 and 9001, so a T1-labelled adapter cannot reach 9002. The comment in coordinator.yaml says this is deliberate (restating prior behaviour). INSTALL.md documents only port-forward access to 9002 (lines 378-384), not any in-cluster-client pattern.
Fix: split 9002 into its own ingress rule limited to an `kubeclaw.io/admin-client: "true"` pod label (plus a matching optional egress policy), document in INSTALL.md.

## #8 Channel tokens expire after 24 h, no renewal (+ comment)
Verdict: CONFIRMED (all claims)
Severity: medium
Effort: S (config/doc) / M (renewal route)
Evidence: channel_token_routes.rs:34 `const MAX_CHANNEL_TOKEN_TTL_SECS: u64 = 86_400;` default via `default_ttl_secs()`, preceded by a `ponytail: fixed ceilings, not configurable per install` comment; ttl 0 or >max rejected. Only route is POST channel-tokens (mint). kubeclaw-admin.rs:~441 `#[arg(long, default_value_t = 86400)] ttl_secs`. INSTALL.md:~412-426 channel-token section says nothing on TTL/renewal (the 3600 example is at line 402, i.e. a different command; "ttl" grep shows no channel-token TTL doc). exchange.rs:43 `EXCHANGE_MAX_TTL = 900 s`; workload-identity spec says "no channel-to-capability path" and channels stay mediated; the exchange is capability-only (comment accurate).
Fix: make max TTL configurable (env) and document re-mint cadence; longer term add SA-token exchange for channel workloads.

## #9 No conversation history API for adapters (+ comment)
Verdict: CONFIRMED
Severity: low-medium (feature gap)
Effort: M (read-only history rpc) / S (doc statement)
Evidence: channel.proto:4-7 single `rpc Session(stream ChannelMsg) returns (stream CoordinatorMsg)`; blob.rs:388-389 only POST /v1/blobs and GET /v1/blobs/:sha256; admin route table (admin/mod.rs ~315-470) has tasks/turns/schedules but no conversation/message listing. docs/channel-adapter-guide.md has no statement that adapters own transcripts. Comment's deletion claim: grep crates/*/src finds no conversation delete (store/attachment.rs:344 says "no code path deletes a `conversation` today"); only a schedule check referencing "deleted or garbage-collected". The divergence/NetworkPolicy points are consistent with the T1 egress (coordinator 9000/9001 only), but pod-local storage is inference.
Fix: add a statement to the adapter guide now; optionally a principal-scoped history rpc/stream.

## #10 Coordinator needs a Kubernetes client; no job-runner-less mode
Verdict: CONFIRMED (observed Compose behaviour is UNVERIFIABLE without running; plausible from kube semantics)
Severity: low (dev experience)
Effort: S-M
Evidence: bin/kubeclaw-coordinator.rs:455-457 `kube::Client::try_default().await.context("building an in-cluster Kubernetes client")?`, then `K8sJobRunner::new(...)` (~460) and `K8sTokenReviewer::new(review_client)` (~740). jobs/mod.rs:27-30 `pub use fake::FakeJobRunner;` but grep of crates/coordinator/src/bin finds no use of it and no JOB_RUNNER setting. config.rs:169-181 requires KUBECLAW_NAMESPACE, KUBECLAW_RESTRICTED_DNS_IP, KUBECLAW_WORKSPACE_INIT_IMAGE (each `.map_err(... must be set)`). Error text says "in-cluster" though try_default also reads kubeconfig (correct per kube crate). No docs on a dev mode (grep docs/INSTALL.md for compose/kubeconfig: none).
Fix: `KUBECLAW_JOB_RUNNER=fake|none` wiring FakeJobRunner and an unavailable TokenReviewer, relax the three required vars in that mode, fix error text.
# Verdicts for issues 11-20 (v2 @ e683a1a)

## #11 No health endpoint on broker / 3 of 4 coordinator listeners
Verdict: CONFIRMED (minor: PROJECT-STATE.md:287 is the only prose mention of /healthz; INSTALL has none)
Severity: low
Effort: S (HTTP /healthz on admin + broker); M (gRPC health service)
Evidence: gateway/mod.rs:994 `.route("/healthz", get(healthz)...)`; only /healthz in crates (grep: gateway/mod.rs, tests/gateway_pipeline.rs). No tonic_health anywhere. broker/src/proxy.rs:192-193 only `/keys`, `/verify/:entry_id`. deploy/base/coordinator.yaml readiness+liveness `tcpSocket: port 9000`; broker.yaml `tcpSocket: port 8443`. docs/INSTALL.md has no healthz.
Fix: add GET /healthz to admin router and broker router, tonic-health on 9000, switch probes, one INSTALL line.

## #12 oidc_jwt channel ID token is also a valid admin login
Verdict: CONFIRMED
Severity: medium-high (SECURITY-RELEVANT: credential reuse across trust boundary; token needs the admin's own token to be seen by an adapter, bounded by exp)
Effort: M (separate admin audience/config + optional nonce)
Evidence: kubeclaw-coordinator.rs:549-560 builds ONE `OidcVerifier::new(issuer, audience, jwks_url)`; line 596-598 `OidcAuthenticator::new` built from the same `oidc` verifier (`oidc.as_ref().map(...)`), and the same `oidc` passed into turn deps (line ~718). auth/oidc.rs:118-127 `set_issuer`, `set_audience(&[self.audience])`, `set_required_spec_claims(["exp","iss","aud","sub"])`; no nonce handling anywhere in crates/coordinator/src (grep "nonce" empty). Channel path: channel/mod.rs:1506-1516 passes `signed_payload` as the id token to the same verifier. Admin `/authenticate` route at admin/mod.rs:315.
Fix: add KUBECLAW_ADMIN_OIDC_AUDIENCE (separate verifier for admin) and optional nonce check on `oidc` credential.

## #13 Admin permissions have no read-only form
Verdict: CONFIRMED
Severity: medium
Effort: M (touch ~14 route files, split GET vs mutate, add admin-implies-read, migrate existing grants/tests)
Evidence: admin/mod.rs:580 `verb: Verb::Admin` is hard-coded in `require_admin_grant(policy, principal, resource)` (no verb parameter); all route files call it with a const GRANT. `Verb::Read` exists (policy/permission.rs:4-8) and `allows` matches the verb exactly (`g.verb == verb`, :79-83), so no implication. Shared grants: binding_routes.rs:46 `admin:roles`; identity_routes.rs:18 `admin:users` (list_identities and clear_relink share it); service_token_routes.rs:17 `admin:capabilities`. Also channel_token_routes.rs uses a hand-written "admin:channel-tokens". Same GRANT used for list and mutate in e.g. role_routes.rs:74/185/198/239.
Fix: give require_admin_grant a Verb param, use Read for GETs, and make the policy engine treat Admin as implying Read on the same resource.

## #14 OutboundStart cannot be correlated with its Inbound (+ comment)
Verdict: CONFIRMED (known/accepted-risk; both comment claims also hold)
Severity: medium on multi-user adapters (cross-user reply misdelivery is possible in an adapter that follows the guide literally); low otherwise
Effort: S for proto fields (additive), M to populate (sink must carry idempotency_key/native_message_id/origin)
Evidence: channel.proto `message OutboundStart { string turn_id = 1; string conversation_ref = 2; }`. Guide :257-261 "Bind each reply to its message by arrival order". Spec turn-control R1/R2 (lines 81-82) deliberately FIFO.
Comment claim 1 (dropped replay, no Start/End shifts a FIFO queue): holds. Guide :263-264 and :338-339 "dropped silently: no Start, no End". An arrival-order binder then mispairs every later reply.
Comment claim 2 (guide s11 rule unfollowable): holds. Guide s11 "decide by the `turn_id` you have already seen" but the turn_id is first seen on the Start itself; reference/channel-http/src/main.rs:491-499 `resolve()`: if turn_id unbound, `waiting.pop_front()` binds it to the oldest waiter, so an unsolicited follow-up Start steals a waiting user message. Guide s11 itself says "there is no flag" marking follow-ups.
Fix: add idempotency_key/native_message_id and an origin enum to OutboundStart; answer a dropped replay with an explicit End (or document that adapters must not use FIFO).

## #15 No acknowledgement of Register (+ comment)
Verdict: CONFIRMED
Severity: low
Effort: S-M (new CoordinatorMsg oneof variant; proto-additive; conformance + guide updates)
Evidence: CoordinatorMsg oneof has outbound_start/chunk/end, presence, redact only. channel/mod.rs:~232-290: after a good credential, `registry.attach(...)` and no tx.send. Guide :319-320 "The coordinator does not tell you at Register." Comment limits: channel/mod.rs:39 CONVERSATION_BUSY_CODE (queue 8/4 are guide-documented numbers), blob.rs:24 `MAX_ATTACHMENT_BYTES: usize = 5 * 1024 * 1024`; none sent at Register. All hold.
Fix: add `Registered{instance_id, verification, effective_features, limits, server_version}` as an additive frame.

## #16 Non-Register first frame is a silent clean close
Verdict: CONFIRMED
Severity: low
Effort: S
Evidence: channel/mod.rs:~287 `_ => return, // non-conforming first frame: nothing to attach, connection dropped` with no tx.send and no tracing. The bad-credential arm directly above explains that a clean close causes a 500ms hot loop and therefore sends `Status::unauthenticated`; the same reasoning applies here.
Fix: send `Err(Status::invalid_argument("first frame must be Register"))` and `tracing::warn!`.

## #17 Register.channel_type and version are never checked
Verdict: CONFIRMED (guide documents sending them, not what is validated)
Severity: low
Effort: S (compare against channel_instance's type; reject with FAILED_PRECONDITION/INVALID_ARGUMENT)
Evidence: only `auth::verify_channel_credential(&deps.pool, &register.instance_id, &credential)` (channel/mod.rs:~236); grep of channel_type / .version in crates/coordinator/src/channel/ finds no use (only the proto fields). Guide :58 says to send `Register{instance_id, channel_type, version, features}` with nothing on validation.
Fix: look up the instance's type, reject mismatch with a clear status, document what Register is validated against.

## #18 Manifest `features` required but unused; cannot express consulted_links / redaction
Verdict: CONFIRMED
Severity: low-medium (misleading policy surface; it blocks nothing but forces junk input, and the manifest cannot mirror the two newer features)
Effort: S (make optional + document) or M (enforce as cap)
Evidence: manifest-channel.schema.json `required: [..., "features"]`, features `additionalProperties:false` with only streaming/attachments/threads/reactions/max_message_bytes (all required). channel.proto Features has consulted_links=6, redaction=7; guide :84-85 tells adapters to declare them. registry_routes.rs:704 `validate(SchemaKind::ManifestChannel, body)`. Stored value only written (store/registry.rs:806-818) and read back into the struct (:302, 849-858); runtime features come from `register.features.unwrap_or_default()` (channel/mod.rs:282) and ConnectionRegistry (sink.rs:42,115,206). No consumer of manifest features found.
Fix: make `features` optional and document Register as authoritative (or enforce as cap and add the two fields).

## #19 Manifest max_message_bytes cannot say "no limit"
Verdict: CONFIRMED
Severity: low
Effort: S (schema minimum 0)
Evidence: schema `"max_message_bytes": {"type":"integer","minimum":1}` and in `required`; guide :85 "(0 = none)" for Register. Since manifest features are unused (#18) the effect is purely cosmetic/friction.
Fix: `minimum: 0` or resolve with #18.

## #20 Channel manifest requires an unused image digest (+ comment)
Verdict: CONFIRMED (comment too)
Severity: low
Effort: S
Evidence: schema requires `image` with pattern `^[^\s]+@sha256:[a-f0-9]{64}$`; migration 0018 enforces it in DB. Uses: store/registry.rs:806-815 (write) and registry_routes.rs:~765 (`image = %m.image` log). No coordinator code spawns a channel image (the only image consumers are tool jobs: jobs/k8s.rs:629 for tools). INSTALL.md:44-48 lists channel_manifest.image under "Tool images ... K8sJobRunner ... spawns as a Job", which is inaccurate for channels. Comment: only shape is validated, no registry lookup anywhere, so a nonexistent digest is accepted (consistent with the regex-only check).
Fix: make `image` optional for channel manifests (relax schema + a migration to drop the CHECK/NOT NULL), or document it as informational and fix INSTALL.md:44-48.
# Verdicts for issues #21-#30 (v2 @ e683a1a, read-only)

## #21 Channel instance `config` required but read by nothing
Verdict: CONFIRMED
Severity: low
Effort: S
Evidence: crates/proto/schemas/manifest-channel-instance.schema.json `"required": ["id","type","config"]`, `"config": {"type":"object"}`. Store only writes/reads it: crates/store/src/registry.rs:1052-1074 (`UPDATE channel_instance SET config = $2`, insert binds config), :1095 returns it. grep of crates/coordinator/src finds no consumer of an instance's config (no `.config` on ChannelInstance outside admin/channel_instance_routes.rs:58,134,175, which only pass it to the store). e2e fixtures all send `"config": {}`. docs/INSTALL.md never describes the field. Reference adapters take env vars.
Fix: make `config` optional (default {}) and document it as an opaque operator note; or deliver it in the Register ack (only if #15 is pursued).

## #22 Admin API errors bare or plain text; missing permission never named
Verdict: CONFIRMED (all sub-claims checked except the two docs line cites)
Severity: medium
Effort: M
Evidence:
- crates/coordinator/src/admin/mod.rs:~520-590: `authenticated_principal` returns `Err(StatusCode::UNAUTHORIZED)`; `require_admin_grant` returns `Err(StatusCode::FORBIDDEN)` on Deny, no body, resource string not surfaced. Login (`authenticate`, mod.rs:~490-505) is a deliberate bare 401 (doc comment says so; that one is justified).
- Plain text: role_routes.rs:~107-129 `format!("{:?} is not a valid verb")`, `(FORBIDDEN, err.to_string())`; binding_routes.rs:~233 `(FORBIDDEN, err.to_string())`, `(CONFLICT, "binding already exists")`. mod.rs:95 `"invalid JSON body"` fixed text, no field.
- Identity link/unlink return `Result<StatusCode, StatusCode>` (mod.rs:~676, ~775), bare status for all causes.
- user_routes.rs:~96 `return Err((StatusCode::NOT_FOUND, String::new()))`.
- Unknown username -> bodiless 404: task_routes.rs:108, audit_routes.rs:114 via `no_body(NOT_FOUND)`.
- crates/coordinator/src/secrets/mod.rs:~160 `parse_external_ref(raw).map_err(|_| "malformed external reference")` discards the parser's message; crates/broker/src/secrets/mod.rs:~190-211 has `expected k8s:<name>#<key>` / `vault:<mount>/<path>#<field>` text.
- secret_routes.rs:26 `BACKEND_READ_ONLY = "backend_read_only"` returned as 409 body; service_routes.rs:~161-168 returns `CANNOT_STORE_KEYS` = "this deployment cannot store keys" (secrets/user_services.rs:39) for File backend. Neither names KUBECLAW_SECRET_BACKEND.
- docs/INSTALL.md:~803 says "409 Conflict (no body; the CLI prints its generic `conflict`)" - so the 409-with-no-body is documented, but the missing permission name is not.
Note: the missing permission name is partly deliberate (fail-closed, no probing), though the grant strings are static and the caller already knows the endpoint; naming the required permission leaks little.
Fix: one `{code, message, field?, required_permission?}` JSON error type used by every admin handler; pass parser/setting detail through (keep login bare).

## #23 `admin:*` permission names inconsistent; typos accepted silently
Verdict: CONFIRMED
Severity: medium
Effort: S (validate) / M (alias + rename)
Evidence: distinct `admin:` grant strings in coordinator/src: audit, capabilities, channel_instances, channels, channel-tokens, groups, quota, roles, schedules, secrets, services, tasks, tools, turns, users = 15. channel_instance_routes.rs:23 `const GRANT = "admin:channel_instances"`; channel-tokens uses hyphen. crates/store/src/rbac.rs:~465-479 `valid_resource_string` checks only `kind:name` charset (`safe_charset(kind)`, `name` = `*` or `[a-z0-9_-]+`), so `admin:channel-instances` passes. role_routes.rs:~111-117 calls only valid_verb/valid_resource_string. docs/INSTALL.md:391 lists `admin:{tools,capabilities,channels}`; other pages mention tasks, turns, schedules, secrets, services individually (INSTALL.md:778,860,967,1313,1543) but no full list exists.
Fix: for verb=admin, reject (400, naming the known set) or warn on unknown `admin:<x>`; add one canonical table to INSTALL.md; optionally accept both spellings.

## #24 Conformance suite: self-check cannot fail, no scheme-specific coverage (+ comment)
Verdict: CONFIRMED (all claims)
Severity: medium
Effort: M
Evidence:
- conformance/channel/src/lib.rs:~707-744 `check_missing_credential_rejected`: doc comment "This does not depend on the adapter under test - the harness dials its own listener"; it connects with ChannelServiceClient to the harness's own `addr`.
- :92-97 doc: attachments/consulted-links checks "PASSIVE".
- :562-573 `if max_bytes > 0 && inb.text.len() > max_bytes {fail} else {pass_shared}` -> passes whenever max_bytes==0 or the adapter never sends oversize text. docs/channel-adapter-guide.md:~222 describes only the last two checks as passive.
- grep of lib.rs: no occurrence of `signed_payload`, `Redact`, `unsolicited`. adapter_attested coverage = only the three warn-only G7 advisories (:141-200).
- Comment: lib.rs:~190-200 `if e.with_fingerprint > 0 {pass} else {warns.push(ATTESTED_FINGERPRINT "no Inbound carried attested_fingerprint...")}` is scheme-blind; channel.proto:~103-106 says field 12 is "Read only on weak schemes (none, adapter_attested)".
Fix: rename/remove the self-check (or move to harness unit tests); add `--scheme` flag selecting scheme checks (oidc_jwt must send signed_payload) and gating the fingerprint advisory; mark max_bytes passive in the guide.

## #25 Expired ID token indistinguishable from other verification failures (+ comment)
Verdict: CONFIRMED (comment's log observation: refuted-in-part, see below)
Severity: medium
Effort: M (needs proto-visible codes + guide table + spec amendment)
Evidence: crates/coordinator/src/channel/mod.rs:35 `SETUP_FAILED_CODE = "turn_setup_failed"`, :37 VERIFIED_IDENTITY_UNAVAILABLE; returned at :538, 562, 572, 580, 642 (verify_inbound `Err(&str)`), and 790/807 via `Admit::refuse(SETUP_FAILED_CODE, ...)`; :790 is scheme-lookup failure, :807 is dedupe-key computation failure -> same code/text. docs/channel-adapter-guide.md:270 `turn_setup_failed | verification, dedupe store or conversation failed`. Spec docs/specs/2026-10-05-v2-turn-control.md:~150-153 records single message as fail-closed. The OIDC arm at :523-540 has the cause only in `tracing::error!(error=%e, ...)`.
Comment's operator-vs-user axis: valid and correct (no-verifier, JWKS failure, dedupe failure are operator-side and map to the same code).
Comment's log claim: the OIDC refusal IS logged at `error` level ("rejecting turn: identity verification failed"), which shows at default levels; so a refused token would be logged. The reporter's run simply never provoked one (they say so). Not a bug.
Security: distinct codes reveal only things the token holder already knows; the spec's "never assume/leak" intent is satisfied if identity_disabled is deliberately kept generic or limited to user-side states. Low leak risk, but "disabled" does confirm account existence/status to the adapter (an authenticated token holder) - acceptable.
Fix: add `identity_expired` / `identity_invalid` / `identity_unavailable` (operator-side) codes (keep disabled folded into invalid if account-status leakage is a concern); thread a typed error out of verify_inbound instead of &'static str; document in guide table.

## #26 Admin API success responses inconsistent
Verdict: CONFIRMED
Severity: low (usability)
Effort: L (breaking change risk) / S for a documentation table
Evidence: role_routes.rs:~192-196 `list_roles_route -> Json<Vec<RoleResponse>>` (bare array); turn_routes.rs:66 `Json(json!({"turns": rows}))`; task_routes.rs:~117-121 `{"tasks": ..., "limit":..., "offset":...}` (paginated). identity link/unlink return bare StatusCode (mod.rs:~676,775). service_routes.rs:~315-325 delete returns 204 on success and `(ACCEPTED, "deleting")` plain text on pending. deny_unknown_fields only at secret_routes.rs:113,195 and service_routes.rs:133 (rest of admin bodies ignore unknown fields by serde default). Not exhaustively re-checked: registry_routes `{}` vs `{"warnings"}` and the `credential` vs `token` naming (spot-plausible, not verified line-by-line).
Docs: no response-shape table in docs/INSTALL.md.
Fix: first document a table; then adopt a list envelope and return resource on mutations for new routes only (avoid breaking existing clients).

## #27 KUBECLAW_BROKER_ANTHROPIC_BASE_URL not validated
Verdict: CONFIRMED
Severity: low (default deploy sets a correct value in deploy/base/coordinator.yaml:111; only manual misconfig bites)
Effort: S
Evidence: crates/coordinator/src/bin/kubeclaw-coordinator.rs:~474-476 `.strip_suffix("/anthropic").unwrap_or(&config.broker_anthropic_base_url)`; crates/coordinator/src/llm/anthropic.rs:485 `format!("{}/anthropic/v1/messages", self.broker_base_url)`; crates/coordinator/src/config.rs:177-178 `std::env::var(..).map_err("... must be set")` only; doc comment config.rs:46-55 describes shape. grep: docs/INSTALL.md and every other docs/*.md have 0 mentions of the variable (only deploy/base/coordinator.yaml and docs/plans/*). reference/fake-llm/src/lib.rs:~977 routes only `/v1/messages`, `/v1/embeddings`, `/v1/chat/completions`; e2e routes via a broker `anthropic` catalog entry (e2e/manifests/broker-catalog-patch.yaml:164).
Fix: in Config::from_env, error if value does not end in `/anthropic`; document variable + broker requirement in INSTALL.md; optionally add `/anthropic/v1/messages` route to fake-llm.

## #28 OIDC verification accepts RS256 only, requires kid (+ comment)
Verdict: CONFIRMED (including comment)
Severity: medium (blocks ES256/PS256 and single-key IdPs; fails closed, so not a security flaw)
Effort: S-M
Evidence: crates/coordinator/src/auth/oidc.rs:118 `Validation::new(Algorithm::RS256)`; :110-112 `.kid.ok_or_else(|| "token header carries no kid")`; :43 `CLOCK_SKEW_LEEWAY_SECS: u64 = 60` applied :119; :127 `set_required_spec_claims(&["exp","iss","aud","sub"])`; email/groups optional claims (:55, :69). Docs grep (RS256|ES256|kid|leeway): no OIDC mention in INSTALL.md/channel-adapter-guide.md of any of these; only the unrelated EdDSA delegation-token text in capability-author-guide.md.
Fix: allow-list RS256/ES256/PS256 (match JWK alg/kty), fall back to the sole JWK when no kid, add an "OIDC requirements" subsection to INSTALL.md (alg, kid, claims, 60 s leeway, email/groups).
Security: widening algorithms must pin the algorithm from the JWK, never from the token header, to avoid alg confusion.

## #29 `Inbound.ts` has no documented unit
Verdict: CONFIRMED
Severity: low
Effort: S
Evidence: crates/proto/proto/kubeclaw/channel/v1/channel.proto:99 `int64 ts = 7;` with no comment (neighbouring fields 12+ are commented). docs/channel-adapter-guide.md:~112-113 "Inbound `reply_to` and `ts` are carried on the wire but are not used by the coordinator today". Reference adapters: reference/channel-http/src/main.rs:132-136 `now_millis()` = `as_millis() as i64`, used at :159,:197; reference/channel-web/src/main.rs:186 `ts: now_millis()`.
Fix: comment `// Unix epoch milliseconds, adapter's clock; not read by the coordinator today` in the proto and the guide.

## #30 Replayed queued message announced with Start adapter must un-render
Verdict: CONFIRMED (and already labelled accepted-risk)
Severity: low
Effort: S (comment) / M-L (protocol change)
Evidence: docs/channel-adapter-guide.md:~333-342 documents exactly the described behaviour ("one that was QUEUED (you had already seen its Start) ... ends with OutboundEnd duplicate_delivery after its Start (do not render it)"; and :~105-107 lists `duplicate_delivery` as not rendered). channel.proto:132 `message OutboundStart { string turn_id = 1; string conversation_ref = 2; }` has no comment saying Start means accepted-or-queued, not running. Docs partly cover the issue (the behaviour), but not the proto comment or the "no running signal" gap.
Fix: add proto comment on OutboundStart ("sent on acceptance, including queued; not a running signal") - the cheap, minimum fix; larger change (OutboundDiscard / Running frame) is a protocol addition.
# Verdicts for issues 31-40 (v2 @ e683a1a, read-only)

## #31 Admin API has no consistent resource key or identity vocabulary
Verdict: CONFIRMED
Severity: low (medium for API consumers)
Effort: M (breaking wire change; L if versioned)
Evidence:
- crates/coordinator/src/admin/mod.rs:~593-625 `UserSummary{ id, username, status }`; user routes all `/admin/users/:username/...` (mod.rs:~321-331). UUID never accepted.
- Key names: registry channels `ChannelManifest` has `#[serde(rename="type")] type_` (store/src/registry.rs:295-297) while route is `/admin/registry/channels/:name`; tools/capabilities `name`; instances `id`; tasks/schedules `id` (task_routes.rs:~42, schedule_routes.rs:43); turns `turn_id` (turn_routes.rs:51, route `/admin/turns/:turn_id`).
- task_routes.rs:~42 `"principal": row.principal.0.to_string()` (UUID, plus a separate `"username"`); filter `principal` is resolved as USERNAME (task_routes.rs:~87-94 `SELECT id FROM "user" WHERE username = $1`). Same for schedule_routes.rs:30/43 and turn_routes.rs:54. Audit calls the filter `user` (audit_routes.rs:27, rows carry `username`); services use `owner` (service_routes.rs:239, 245) plus `owner_id`.
- Path+body mismatch rejected: registry_routes.rs:232-237 ("URL name ... does not match manifest name"), also :481; channel_instance_routes.rs doc "checks the URL id matches the body's own `id`".
- Nuance: rows also carry a `username` field next to the UUID `principal`, so a client can feed `username` back; the specific claim "a row's `principal` cannot be fed back into the `principal` filter" is literally true.
Fix: Pick one vocabulary in a v2 admin view (`name`/`id` as key, `*_id` for UUIDs, `user=<username>` everywhere), keep old fields as aliases for a release.

## #32 Several admin resources have no URL of their own: no GET by key, deletes take JSON body
Verdict: CONFIRMED
Severity: medium (HTML-form/proxy hazard is real: DELETE bodies are dropped by some proxies)
Effort: M
Evidence:
- mod.rs router: `/admin/bindings` post+delete+get on the collection (delete_binding_route takes AdminJson); `/admin/identities` get/post/delete on collection (unlink_identity_route); `/admin/quota` put/get/delete on collection, `delete_quota_route(AdminJson<DeleteQuotaRequest{subject,kind}>)` (quota_routes.rs:~205-260).
- binding_routes.rs doc: "`DELETE /admin/bindings` (a JSON body on DELETE, matching `/admin/identities`' existing precedent)"; plan cited at docs/plans/2026-09-25-v2-registry-authz.md:~4169 says the same.
- No GET by key: `/admin/services/:id` = delete only; `/admin/schedules/:id` = delete only; `/admin/turns/:turn_id` = delete only; `/admin/secrets/:name` = put+delete; `/admin/groups/:name` = delete only; no `/admin/users/:username` GET. (Tasks do have GET :id; groups have /members.)
Fix: Add item routes (or query-string subject) for bindings/identities/quota and GET on users/groups/services/schedules/turns/secrets item paths; keep body DELETE as deprecated alias.

## #33 Three pagination styles, most lists unpaginated
Verdict: CONFIRMED
Severity: low-medium
Effort: M
Evidence:
- tasks: task_routes.rs returns `{"tasks":[..],"limit","offset","has_more"}` using validation::schedule_page (validation.rs:464, limit 1..=500, error text "limit must be between 1 and 500"); schedules the same.
- audit: audit_routes.rs `limit` (validation::audit_limit 1..=1000, validation.rs:453) + `before_id`, returns `Json<Vec<AuditRowResponse>>`: bare array, no more-indicator (client can only infer from len < limit).
- list_users, list_channels_route (`Json<Vec<ChannelManifest>>`), roles, groups, bindings, quota, services, secrets, registry lists: no params.
- Docs: only schedule form documented, docs/INSTALL.md:792 ("Pagination: `has_more` in the body"); docs/PROJECT-STATE.md:881 mentions audit before_id.
- Minor correction: tasks are also paginated (issue lists tasks in the first style, consistent).
Fix: Common list envelope `{items, next_cursor}` with limits on all lists; document in a REST reference.

## #34 Linked identities cannot be listed
Verdict: CONFIRMED
Severity: medium (visibility/audit gap; no security hole, but operators cannot enumerate links)
Effort: S
Evidence:
- identity_routes.rs:~25-36: `if q.needs_relink != Some(true) { return Err(StatusCode::BAD_REQUEST); }` (bodiless 400); doc comment "400 unless `needs_relink=true`: this listing exists only for the re-link workflow."
- docs/specs/2026-10-09-v2-device-bound-identity.md:296 states the route exists for needs_relink because "today no surface shows which identities are `needs_relink`".
- identity::list_needs_relink (store/src/identity.rs:705) hardcodes `WHERE i.needs_relink`; `RelinkEntry` returns provider, subject, username, fingerprint_pinned.
- The query already joins `user`; a full listing is a trivial query change.
Fix: Make `needs_relink` an optional filter (None = all rows), keep `instance` filter, return a message body on bad input.

## #35 Service-token mint and rotate reject a POST without a JSON body
Verdict: CONFIRMED
Severity: low
Effort: S
Evidence:
- service_token_routes.rs:112-116 and :166-170: `AdminJson(body): AdminJson<ServiceTokenRequest>`; struct (line 22-26) is `#[derive(Deserialize, Default)] { #[serde(default)] ttl_secs: Option<u64> }`, so Default already exists, unused for the missing-body case.
- AdminJson (mod.rs:61-100) wraps `Json::<T>::from_request`, which rejects an absent body/content-type (MissingJsonContentType arm visible at mod.rs:~88) as a 4xx.
- CLI sends `{}` (bin/kubeclaw-admin.rs:~520-525, not re-opened line by line; claim consistent with Default struct).
- Comparison holds: rotate_channel_instance_credential_route takes no body.
- Status nuance: missing content-type from axum is 415 by default, but AdminJson maps rejections (check mod.rs:~90-100); an empty body with JSON content-type is 400. Either way a bodiless POST fails.
Fix: Extract body as `Option<AdminJson>`/`Bytes` and default via `ServiceTokenRequest::default()` when empty.

## #36 Conformance harness behaviour undocumented / undecided checks give no hint (+ comment: no driver callback, fixed 30s run)
Verdict: CONFIRMED (all sub-claims)
Severity: medium (third-party adapter onboarding; no security impact)
Effort: M
Evidence (conformance/channel/src/lib.rs):
- Forced drop: `force_drop` set for the first Inbound ever (:~578-590), reply is only `OutboundStart{turn_id:"conformance-forced-drop"}` then stream ends (:~614). docs/channel-adapter-guide.md section 9 (lines ~216-239, "## 9. Conformance") says nothing of this; grep for "forced|two messages|idle" in the guide finds no hit. Guide section 10 says "Every Inbound you send gets a Start and exactly one End".
- Two messages needed: only in reference tests' comments (reference/channel-web/tests/conformance.rs:8-10, channel-irc/tests/conformance.rs:5-10 "two real, distinct ... messages, spaced apart in time").
- Idle close: `CHECK_TIMEOUT = 5s` (:231); session loop `tokio::time::timeout(CHECK_TIMEOUT, inbound.next()) ... _ => break` (:~436-438) applies to every wait after Register, not just the Register wait; the SessionState comment (:~253-261) admits "closing an otherwise-healthy idle connection".
- Undecided checks: `for check in ALL_CHECKS ... detail: format!("no evidence observed before the {SESSION_TIMEOUT:?} session timeout")` (:~805-811), identical text for all.
- "seven checks": lib.rs:771 doc comment; reference/channel-{web,irc,matrix}/tests/conformance.rs comments ("7 checks"); ALL_CHECKS has 9 (:219-229) and guide says nine.
- Comment claims: `run_channel_suite(bind)` / `run_channel_suite_on(listener)` are the only entry points, no trigger callback; `tokio::time::sleep(SESSION_TIMEOUT).await` unconditional (:~791), SESSION_TIMEOUT = 30s (:236). All confirmed.
Fix: Document forced drop + two-message + idle behaviour in guide section 9; per-check "needs ..." messages; apply 5s only to Register wait; add `run_channel_suite_with(trigger)` that returns as soon as all checks are decided; fix "seven" comments.

## #37 idempotency_dedup passes without the cut message ever being resent
Verdict: CONFIRMED
Severity: low-medium (conformance gives false assurance about replay; ties to guide delivery rules)
Effort: S
Evidence: conformance/channel/src/lib.rs:~590-612:
  `if is_expected_resend { ... pass } else if s.seen_idempotency_keys.insert(key.clone()) { pass } else { fail ("second Inbound with no intervening forced disconnect") }`
  Any new unseen key hits the `insert` branch and passes; `forced_drop_key` is only cleared on exact resend and never required. (Also note: the forced-drop message itself skips this block via `!force_drop`, so the check can pass on the very first post-drop message regardless of key.) Guide delivery rule ("replay your unacknowledged messages with the same keys") is not verified.
Fix: Fail (or at least warn) at session end if `forced_drop_key` is still `Some`; otherwise rename the check.

## #38 `kubeclaw-store seed` exits 1 when the admin already exists
Verdict: CONFIRMED
Severity: medium (breaks idempotent init Jobs / compose; easy workaround exists)
Effort: S
Evidence:
- crates/store/src/seed.rs:~25-37: `ON CONFLICT (username) DO NOTHING RETURNING id ... .ok_or_else(|| anyhow::anyhow!("admin user '{username}' already exists"))?`; doc comment: "Fails if `username` is already taken -- re-seeding never silently resets an existing admin's password."
- bin/kubeclaw-store.rs:~74-90: `seed_admin(...).await?` in `#[tokio::main] async fn main() -> anyhow::Result<()>`, so Err => exit code 1; no distinct code, no `--if-missing` flag (Command::Seed has only admin_username + password group).
- docs/INSTALL.md section 10 (lines ~284-296) silent on re-run.
- Comment claims: e2e/tests/support/mod.rs:~1770-1780 does `DELETE FROM "user" WHERE username = ...` before re-seeding with comment "`kubeclaw-store seed` refuses to reset an existing admin's password (by design)". Confirmed. Probe/exit-code claim also confirmed (no flag).
- Reproduction with compose: UNVERIFIABLE here but follows directly from the code.
Fix: Add `--if-missing` (exit 0, no changes) or make "already exists" exit 0/dedicated code (e.g. 3); document in INSTALL section 10.

## #39 Origin of the channel session credential is undocumented
Verdict: CONFIRMED
Severity: medium (onboarding blocker for adapter authors/operators)
Effort: S
Evidence:
- grep "channel-instance" in docs/*.md: no hit in INSTALL.md or channel-adapter-guide.md (only docs/PROJECT-STATE.md mentions it).
- docs/INSTALL.md:412-422: "Per channel, mint its tunnel/session credential ... `kubeclaw-admin channel-token mint`" -- that is a tunnel/broker token (POST /admin/channel-tokens), not the gRPC session credential.
- Session credential: channel_instance_routes.rs:~185-190 returns `{ "credential": credential }` on 201 Created from PUT /admin/channel-instances/:id ("credential minted, never logged"); CLI `ChannelInstanceAction::Put` (bin/kubeclaw-admin.rs:~386-420) doc: "A credential is minted and printed ONLY on create." Subcommands: put/get/list/delete/rotate-credential; no `create`.
- docs/channel-adapter-guide.md:49 says "authenticates with its per-instance credential (`x-kubeclaw-channel-credential` metadata)" without saying where it comes from.
- docs/specs/2026-09-26-v2-irc-channel.md:~36 (row I16): "minted once by `kubeclaw-admin channel-instance create`" -- wrong, real subcommand is `put`. Also says it is "separate from the tunnel token", the only place the distinction is drawn.
Fix: INSTALL step "create a channel instance (`channel-instance put --file ... --credential-out`)"; guide paragraph on the two secrets; fix INSTALL 12 wording and spec `create` -> `put`.

## #40 No admin REST reference
Verdict: CONFIRMED (with small corrections)
Severity: medium (doc gap; CORS gap is a deployment gotcha, not a vulnerability. Absence of CORS is the safe default)
Effort: L (full reference/OpenAPI), S for the CORS/session notes
Evidence:
- docs/ has only INSTALL.md, PROJECT-STATE.md, author/adapter guides, specs, plans; no REST reference or OpenAPI file. Grep for openapi/cors/same-origin in docs/*.md: no hit. No cors layer in crates/coordinator/src or Cargo.toml (grep -i cors: no match) => no CORS headers, confirmed.
- Session lifetime: mod.rs:102 `const SESSION_TTL: Duration = Duration::from_secs(3600);`, used at :173; not stated in INSTALL (grep found no hour/ttl line for sessions).
- `external_ref`: issue's cited INSTALL lines are roughly right but the term itself is not used; INSTALL documents the reference syntax (`vault:<mount>/<path>#<field>`, INSTALL.md:1481; `k8s:<name>#<key>` ~1455 via `secret register --ref`) and that `file` backend cannot hold managed secrets / services (~1380, ~1575: "`file` cannot hold managed secrets"). So prose coverage exists for the CLI; the HTTP JSON field name/shape is the undocumented part. PARTIAL on that sub-claim.
- channel-tokens `principal`/`workload`: channel_token_routes.rs:47-49 `workload: String, principal: String` plain strings; no existence validation in the struct; shown only as CLI placeholders (INSTALL.md:~417-421 `<instance-name>`). Confirmed.
Fix: Add docs/ADMIN-API.md (or generated OpenAPI) listing routes/bodies/errors/grants/session TTL, plus a "no CORS: use a same-origin proxy" note; validate `principal`/`workload` against instances or document them.
# Verdicts for issues #41-#49 (v2 @ e683a1a2)

All nine are documentation/contract gaps; none is security-relevant in the code sense (see #43, #47 for adjacent notes).

## #41 No way for a third party to obtain the proto or the conformance harness
Verdict: CONFIRMED (forge-401 and cargo-git-auth claims UNVERIFIABLE here; rest of comment confirmed/partial)
Severity: medium (blocks every outside adapter author's first build)
Effort: M (docs S; tags + release binary/image M; a split `kubeclaw-channel-proto` crate L)
Evidence:
- conformance/channel/Cargo.toml:20 `kubeclaw-proto = { path = "../../crates/proto" }`; no `publish`/tags anywhere (`git tag` empty); workspace version `0.1.0` (Cargo.toml:32).
- conformance/channel/src/lib.rs:745-751 "Kept as the published entry point (third-party adapter authors call this)"; main.rs:16 is the only run instruction (`eprintln!("point the adapter under test's KUBECLAW_COORDINATOR_ADDR at ...")`).
- docs/channel-adapter-guide.md section 9 (l.216) names `kubeclaw-conformance-channel` but never says how to obtain or run it; no mention of `kubeclaw-proto` dependency/vendoring in guide or INSTALL (grep "git dependency|submodule|vendor" empty).
- crates/proto/Cargo.toml: `prost = "0.13"`, `tonic = "0.12"`, plus unconditional `serde_json`, `jsonschema`, `once_cell` (no features) - comment's dependency-bloat and exact-pin claims hold. Re-exports: not checked in depth, no evidence of re-export.
- crates/proto/src/lib.rs:26-28 "an outside author can never depend on `kubeclaw-proto`" - exact text present. It is about the tool-author/TOKEN_HEADER context (l.20-33) but does contradict the channel guide's implied dependency; confirmed as a wording contradiction.
- UNVERIFIABLE: forge answering anonymous clones with 401 and cargo's builtin git client failing while `git ls-remote` works (needs the forge/network; settle with `git ls-remote` + `cargo fetch` from a clean container). Note memory says v2 is pushed to forgejo only.
Fix: add a "Consuming the contract" section to the channel guide (tagged git dep or vendored .proto, pinned tonic/prost versions, `CARGO_NET_GIT_FETCH_WITH_CLI=true` note, how to run conformance); tag releases; fix the lib.rs comment; later feature-gate or split a channel-only proto crate.

## #42 Reference adapter conventions (env vars, bound-address line) undocumented
Verdict: CONFIRMED
Severity: low
Effort: S
Evidence:
- reference/channel-http/src/main.rs:68-74 and reference/channel-web/src/main.rs:106-112 read `KUBECLAW_COORDINATOR_ADDR`, `KUBECLAW_CHANNEL_INSTANCE_ID`, `KUBECLAW_CHANNEL_CREDENTIAL_FILE`, `KUBECLAW_HTTP_BIND` (all `.expect("... must be set")` except bind).
- `println!("KUBECLAW_HTTP_BOUND={bound_addr}")` at channel-http/src/main.rs:1022 and channel-web/src/main.rs:871; explanatory text only in the code comment above it (l.1015-1021).
- grep of docs/channel-adapter-guide.md and docs/INSTALL.md for all five names: no hits. Only docs/plans/2026-10-09-v2-device-bound-identity.md mentions HTTP_BOUND (a plan, not operator/author docs). conformance/channel/src/main.rs:16 mentions COORDINATOR_ADDR in a printed line only.
Fix: add a "reference-adapter conventions (recommended, not required)" table to the channel guide.

## #43 Guide does not say the worked example's HTTP surface is unauthenticated
Verdict: CONFIRMED
Severity: low (security-adjacent: documentation of an identity-spoofing test vehicle; the code is a labelled vehicle)
Effort: S
Evidence:
- reference/channel-http/src/main.rs:154 and :192 `native_identity: user.to_string()` where `user` is from the request body; routes at :661-667 (`/message`, `/cancel`, `/healthz`, `/unsolicited`) have no auth layer (the only `authorization` header at :282 is the outbound blob call).
- Guide l.12-13 "copy its protocol handling, not its HTTP surface" and l.379 "`GET /unsolicited` (an unauthenticated test vehicle: never expose it)" - neither says the caller picks any identity.
Fix: one sentence in the guide intro: "the example trusts the `user` field in request bodies; anyone who can reach it can claim any identity."

## #44 Guide's minimal sequence includes `Ack`, which the coordinator discards
Verdict: PARTIAL (core facts true, but the guide already labels step 5 optional; the comment's open questions are valid)
Severity: low
Effort: S (docs) / M if Ack semantics are actually defined
Evidence:
- Guide step 5 (l.~66): "Send `Ack{turn_id, native_message_id}` once rendered (optional today; see section 3)". Section 3 (l.108-111): `Presence` not sent; "`Ack` and `Error` frames from the adapter are read and discarded ... sending `Ack` is harmless and forward-compatible." So the "optional" caveat exists; the issue overstates by implying it is listed as required.
- crates/coordinator/src/channel/mod.rs:~409-413 `// Ack/Error: read and discarded ... _ => {}`. Presence has no sender in coordinator.
- crates/proto/.../channel.proto:112-120 `message Ack`, `message Error` carry no "reserved/unused" comment; Presence (l.161) likewise; `native_message_id` in Ack is undefined (a different `native_message_id` field exists on Inbound, l.13, with a stated purpose).
- Comment's questions (rendered vs durable, repeated End, redelivery, multi-message replies): none answered anywhere in guide/proto - confirmed gap.
Fix: mark Ack/Error/Presence "reserved, no effect today" in the proto and guide, drop Ack from the minimal sequence, or define its semantics (ack after durable handling, idempotent) before adapters diverge.

## #45 `kubeclaw-store seed` needs a migrated database, but INSTALL says no migrate step
Verdict: CONFIRMED
Severity: medium (fails on the natural init-container/Compose order; misleading doc)
Effort: S
Evidence:
- crates/store/src/bin/kubeclaw-store.rs:70-74 `Command::Migrate => run_migrations(&pool)`; Seed arm (l.75-88) calls only `seed_admin` - no migration.
- crates/store/src/seed.rs:25-30 `INSERT INTO "user" ...` directly -> `relation "user" does not exist` on an unmigrated DB.
- crates/coordinator/src/bin/kubeclaw-coordinator.rs:409-411 `run_migrations(&pool)` at startup.
- docs/INSTALL.md:170-173 "there is no separate `kubeclaw-store migrate` step to run by hand"; section 10 (l.284-296) seeds with no ordering note. True in the Kubernetes flow because step 7 applies the coordinator first, but the migrate subcommand exists and is documented nowhere.
Fix: make `Seed` call `run_migrations` first (idempotent), and amend INSTALL to mention `kubeclaw-store migrate` for non-coordinator-first flows.

## #46 No reference for coordinator env vars; nothing on running outside Kubernetes
Verdict: CONFIRMED (the specific downstream problems #10/#27 are not verifiable from this issue alone)
Severity: medium (docs; blocks dev/test stacks)
Effort: M (table S; a tested "run locally" section/Compose file M)
Evidence:
- crates/coordinator/src/config.rs:~149-182 reads required `KUBECLAW_DATABASE_URL`, `KUBECLAW_NAMESPACE`, `KUBECLAW_CATALOG_PATH`, `KUBECLAW_KEYRING_PATH`, `KUBECLAW_BROKER_ANTHROPIC_BASE_URL`, `KUBECLAW_RESTRICTED_DNS_IP`, `KUBECLAW_WORKSPACE_INIT_IMAGE`, plus optional binds (GRPC 9000, BLOB 9001, ADMIN 9002, GATEWAY 9003) and OIDC vars.
- deploy/base/coordinator.yaml:8-12 lists the same in a YAML comment.
- docs/INSTALL.md: only `KUBECLAW_RESTRICTED_DNS_IP` appears (l.82, incidentally); the Environment table is only for secret backends (l.1405); no hits for running locally / Compose / outside Kubernetes. INSTALL also contains task/gateway env vars scattered by feature, never one reference.
Fix: add a coordinator + broker env-var reference table to INSTALL (generated from config.rs) and a "local development / test stack" section.

## #47 No keepalive guidance; unstated when credential rejection arrives
Verdict: CONFIRMED (including the comment)
Severity: medium (silent, permanent message loss for adapters built from the guide)
Effort: S docs; M to add keepalive to the three reference adapters
Evidence:
- grep -i keepalive|heartbeat in docs/channel-adapter-guide.md, docs/INSTALL.md and the channel proto: none (INSTALL:1247 "half-open" is about circuit breakers, unrelated). Proto has no ping frame.
- Reference adapters: only reference/channel-irc/src/main.rs matches `keep_alive` (IRC-side); channel-http/web/matrix set no client keepalive. reference/channel-http/src/main.rs:~925-932 `client.session(req).await?` then `inbound.message().await?` loop - no timeout on session open.
- Coordinator side: crates/coordinator/src/bin/kubeclaw-coordinator.rs:40-56 consts (30 s interval, 20 s timeout, TCP 60 s) applied at :870-873 - matches the comment; protects only the server side.
- Rejection timing: crates/coordinator/src/channel/mod.rs:~257-262 sends `Err(Status::unauthenticated(..))` through the response channel after the first frame (Register) is read, i.e. the `Session` call returns Ok and the status arrives from `message()`. Reference handles both via `?` + downcast in `backoff_step` (main.rs:~965-978). Guide section 1 only says "end the stream with UNAUTHENTICATED", not when. So the adapter-that-reports-connected-on-open flap scenario is real.
- Coordinator does not close idle streams other than via keepalive/dead peer (no idle timeout found); guide does not state this. The harness 5 s CHECK_TIMEOUT (conformance/channel/src/lib.rs:231) is real.
- UNVERIFIABLE: real half-open behaviour (needs a killed network path/NAT drop test).
Fix: guide section 3: require client HTTP/2 keepalive (e.g. 15 s/10 s, keep_alive_while_idle) + timeout on Session open, state that UNAUTHENTICATED arrives after open (on the first read), that attachment is confirmed only by the stream surviving, and set keepalive in channel-http/web/matrix.

## #48 Nothing explains giving a channel's users tool access / seeing why a tool was withheld
Verdict: CONFIRMED
Severity: medium (an operator ends up with a toolless agent and no visible error; the main onboarding trap)
Effort: M (INSTALL section S-M; warn-on-create M)
Evidence:
- crates/policy/src/sql.rs:260-272 `load_channel_ceiling`: `rb.subject_kind = 'channel_instance'`; doc l.255-259 "A channel instance with no role_binding rows ... ceilings every principal down to nothing". l.365-396 combine `effective(user_grants, ceiling)` where for `none`/`adapter_attested` the ceiling is further capped by the ceiling role (`PermissionSet::effective(&raw, Some(&restricted))`) - so the three-part rule is as stated.
- docs: `channel_instance` in INSTALL only at l.328 ("cannot ... be bound to a user/group/channel instance" - about unverified-ceiling) and l.774; the intersection is stated once in docs/PROJECT-STATE.md:61. No `binding create --subject-kind channel_instance` anywhere in INSTALL/guide (grep). INSTALL 11/11a and guide section 8 describe only the ceiling roles. `audit authz` appears in INSTALL only in other contexts (l.429, 592, 981, 1102...).
- Not verified: that a denied tool is silently absent from the model tool list (not traced); plausible given the description.
Fix: add "Give a channel tool access" to INSTALL (user grant + role bound to `--subject-kind channel_instance` + widened ceiling, with the `audit authz --verdict deny` query); optionally warn in the admin response when a channel instance has no bound role.

## #49 Fake model server cannot hold a turn open; supported way undocumented
Verdict: CONFIRMED (minor inaccuracy: CALL_TOOL is not in the header-doc list the issue cites)
Severity: low
Effort: S (note) / S-M (a DELAY_MS directive)
Evidence:
- reference/fake-llm/src/lib.rs header (l.1-52) documents PAD_TOKENS, summarise, RECALL, RETRY_ONCE_429. `CALL_TOOL:` is defined at l.418 (`TOOL_TRIGGER_PREFIX`) and commented at l.425+, not in the header list - the issue's list is slightly off but the point (no delay directive) stands. grep for sleep/tokio::time/DELAY in lib.rs: none.
- e2e/tests/turn_control.rs:23-24 `LONG_TOOL = CALL_TOOL:http_get:{"path":"/delay/10"}` (go-httpbin delay, needs a cluster tool Job).
- `reference/tool-slow` is referenced only at docs/PROJECT-STATE.md:103 and docs/tool-author-guide.md:12; its src doc (reference/tool-slow/src/main.rs:1) shows it sleeps `arguments.seconds`, but that too needs a tool Job (cluster).
Fix: add a `DELAY_MS:<n>` directive to fake-llm (no cluster needed) and document it in the header; or at minimum note the CALL_TOOL + slow-tool approach there.

---
| issue | verdict | severity | effort | note |
|---|---|---|---|---|
| #41 | CONFIRMED (forge 401 unverifiable) | medium | M | no docs/tags for consuming proto/conformance; proto lib.rs comment contradicts guide; heavy unconditional deps |
| #42 | CONFIRMED | low | S | 4 env vars + KUBECLAW_HTTP_BOUND in neither guide nor INSTALL |
| #43 | CONFIRMED | low | S | caller-chosen identity not stated; /unsolicited warning exists |
| #44 | PARTIAL | low | S | guide already says "optional today"; proto lacks reserved marks; Ack semantics undefined |
| #45 | CONFIRMED | medium | S | seed skips migrations; INSTALL denies migrate exists |
| #46 | CONFIRMED | medium | M | no coordinator/broker env table, no run-locally docs |
| #47 | CONFIRMED | medium | S-M | no keepalive guidance; reference adapters lack it; auth error arrives post-open |
| #48 | CONFIRMED | medium | M | channel_instance binding never documented; empty = deny-all |
| #49 | CONFIRMED | low | S | no delay directive; CALL_TOOL+slow tool needs cluster |
