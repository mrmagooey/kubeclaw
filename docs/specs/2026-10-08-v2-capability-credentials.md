# KubeClaw v2 — third-party credentials for externally-deployed capabilities (interface gap G6b)

STATUS: APPROVED — auto-develop round 2 (round 1 rejected, round 2 approved,
2026-10-08). Base: `v2` @ `b84126c2` (G6a merged). Branch
`feat/capability-credentials`. Roadmap: `docs/plans/2026-10-04-v2-interface-gaps-roadmap.md`
(G6 row, split by G6a's spec and again by this one into G6b and G6c). Extends
`docs/specs/2026-10-07-v2-workload-identity.md` (G6a): this spec adds ONE step
to its exchange route (`POST /v1/service-token`) and ONE pair of fields to its
response. It changes none of G6a's wire contracts for a capability whose
manifest declares no credentials, adds one `Reason`, one `KeyRing` method, one
schema bound and no migration.

Binding authority: `docs/specs/2026-09-12-v2-architecture-design.md` (trust
tiers; the broker is the only egress; a broker credential token is "a guest
list, not a key"), the capability-composition spec (D0: a principal must hold
`credential:<id>` to spend a credential; service mode = `svc:<name>` principal
+ epoch), the registry-manifests spec (a manifest's `credentials[]`), and G6a.

## 1. Goal and non-goals

The user: *"For G6, I imagine most capabilities will come with their own helm
chart or manifest that defines the storage they need, I don't think it's
kubeclaws job to manage that. Kubeclaw needs to have the interfaces designed
so that these third party systems can safely be used by channels and other
capabilities, and so that any llm usage required by the capability can run
safely through kubeclaw."* The standing instruction is "keep developing until
all gaps addressed"; the aim is *"ensure that the foundational capabilities
and interfaces are designed so that kubeclaw can support a wide range of
agentic usage, not necessarily that rag is built into the product"*.

**Problem.** After G6a a chart-installed capability needs no copied secret for
its gateway (LLM) access. It still needs one to call a THIRD-PARTY API through
the broker: today a capability's manifest `credentials[]` has no runtime effect
(it is validated at put and reported by catalog drift, nothing more), and the
broker credential token the capability presents is minted offline by
`kubeclaw-coordinator mint-workload-token` (needs the keyring file on an
operator host, 1 h default TTL) and hand-copied into a Secret (INSTALL.md
section 12; risk 217).

**Goal.** The exchange that already trades the pod's projected ServiceAccount
token for a service delegation ALSO returns a short-lived broker credential
token naming exactly the catalog entries that (a) the capability's manifest
declares, (b) the operator has granted to the capability's service principal
as `credential:<id>`, and (c) are still usable catalog entries. The last
hand-copied secret for a chart-installed capability disappears. The operator
keeps the trust decision: declaring a credential in a manifest confers
nothing; granting `credential:<id>` to `svc:<cap>` through the existing
role/binding routes does.

**G6 decomposition (row 0).** G6a = identity and reach (shipped). G6b (this
spec) = third-party API credentials via the exchange. G6c (next, NOT here) =
capability health/readiness: registry status, a background prober, a circuit
breaker on the per-turn tool listing, admin/CLI exposure.

**Non-goals** (section 20 lists them again): capability health/readiness
(G6c); mTLS coordinator-to-capability (risk 212); a broker ingress policy or a
per-source exchange limiter (risk 214); a reference ValidatingAdmissionPolicy
for capability egress (risk 215); new catalog entries at runtime (the catalog
is loaded once at broker start; this feature only SELECTS among
operator-defined entries); revocation of an already-issued broker token (the
broker is stateless); broker credentials for in-turn capability calls (those
stay credential-free); changing legacy (non-`workload`) capabilities, registry
tool Jobs or D0 for tools; carrying base URLs in the exchange response;
partitioning upstream quota per workload at the broker.

## 2. Decisions (binding: the approved decision log)

Row numbers are the decision log's.

| # | Decision | Section |
|---|----------|---------|
| 0 | **Scope.** G6b = third-party API credentials for workload-identity capabilities through the broker, minted by the exchange. G6c = health/readiness. Deferred to risks: mTLS (R212), broker ingress / per-source limiter (R214), reference VAP (R215). | 1, 20 |
| 1 | **Who holds credential rights.** The capability's service principal; the manifest `credentials[]` is a CEILING. For each manifest id (sorted, deduped) the exchange calls the existing authorizer with exactly `{principal = svc principal id, verb Invoke, resource "credential:<id>", channel None, via "capability:<cap>"}`. Not `turn/tools.rs authorize_credential` (needs a `TurnContext`). One authz audit row per call, so the list is capped at 16 (schema + PUT + exchange). Rights come only from role/binding routes (dominance guard); PUT by an `admin:capabilities`-only actor confers nothing. | 4, 5, 6 |
| 2 | **Delivery.** The same response gains `broker_token` + `broker_expires_at` when the effective set is non-empty, absent otherwise (never an empty-creds token). The exchange NEVER caches a response; the set is recomputed on EVERY exchange after the live mapping and immediately before minting (cache-hit path included). An authorizer ERROR fails the whole exchange closed: 503 `credential_check_unavailable`. | 4, 7, 8 |
| 3 | **Broker token.** `Claims{sub = svc principal UUID string, workload = "capability:<cap>", creds = effective set, exp = the delegation's exp, typ broker}`; the coordinator's existing keyring; rotation must retain the old kid for 15 min. | 6, 11 |
| 4 | **Revocation.** Stateless, so revocation = stop minting plus a residual of at most 15 min (same window as R213). `service-token rotate` cannot revoke an issued broker token. | 12 |
| 5 | **Audit.** No new table; a fixed length-capped grammar in the existing `reason` column; PUT returns a warning naming manifest ids the svc principal is not granted. | 9, 10 |
| 6 | **In-turn and legacy.** In-turn calls unchanged; legacy capabilities keep `mint-workload-token`; tool Jobs and D0 for tools unchanged. | 1, 20 |
| 7 | **Exchange-time catalog re-check.** An independent second gate mirroring `jobs/mod.rs credential_ids`: ids absent from the coordinator's current catalog view and tunnel/verify entries are withheld (`not_in_catalog` / `mode_not_usable`), never failing the exchange. | 5.3 |
| 8 | **Capability side.** The reference vehicle uses the broker token for one catalog entry and refreshes with the delegation; the author guide documents base-URL envs and the re-exchange cadence. | 16, 18 |
| 9 | **Tests.** Unit, integration and e2e. | 15 |
| 10 | **Docs.** Author guide 5h, INSTALL, PROJECT-STATE risks, roadmap. | 18 |
| 11 | **Shared credentials and discovery.** Several capabilities may be granted the same credential; the broker does not partition upstream quota by workload (documented). Base-URL discovery is docs-only; the response carries no URLs. | 13, 18 |

Round-2 clarifications (binding, folded in where they apply):

| # | Clarification | Where |
|---|---------------|-------|
| (a) | The 16-credential cap applies at PUT (400, clear message) AND at exchange time (a stored manifest over the cap gets no broker token, audited `over_cap`); a unit test for each. | 4, 5.2, 10 |
| (b) | The authz loop is skipped ENTIRELY when the manifest list is empty (G6a path unchanged); an authz audit-write failure counts as an authorizer error (fail closed). | 5.1, 5.4 |
| (c) | A NEW Reason `credential_check_unavailable` (503); the exhaustive error-mapping test, the status/type tables and the exchange reason-vocabulary test are updated. | 8 |
| (d) | ONE success audit row per exchange: `exchanged;creds=a,b;withheld=x:not_granted,y:not_in_catalog` (length-capped, ids only); "no audit row, no token" keys on that row; plus the authorizer's own per-credential authz rows (at most 16, documented). | 9 |
| (e) | `via`: the per-credential authorize calls use `capability:<cap>`; the exchange's own rows keep `workload:<ns>/<sa>`. | 5.4, 9 |

Details the decision log left open, each marked **(spec decision)** where it
appears:

| # | Spec decision |
|---|---------------|
| SD1 | The effective-set computation is one pure-plus-one-async pair in a new module `crates/coordinator/src/gateway/credentials.rs`: a pure `plan_credentials(manifest_ids, catalog) -> Plan` (cap, sort, dedupe, catalog filter) and an async `grant_credentials(policy, principal, capability, plan) -> Result<Effective>` (the authz loop). `exchange.rs` calls them; nothing else changes shape. |
| SD2 | Order inside the step: cap check first, then catalog filter, then authorization. Ids that cannot be minted (`not_in_catalog`, `mode_not_usable`) never reach the authorizer, so they cost no authz audit row. |
| SD3 | `ExchangeState` gains `catalog: Arc<Catalog>` (broker crate type), set by a new `GatewayState::with_catalog(Arc<Catalog>)` hook called from `kubeclaw-coordinator.rs` with the catalog already loaded at startup (line ~417). With no catalog wired (a test, a stripped build) the view is EMPTY, so every manifest id is withheld `not_in_catalog`: fail closed. |
| SD4 | `WorkloadMappingRow` gains `credentials: Vec<String>` and the mapping SQL selects `c.credentials`, so the manifest list comes from the SAME live query as the mapping (one read, no second lookup, no cached copy). `Mapping::Active` carries it. |
| SD5 | The over-cap audit token is the literal `*`: `exchanged;withheld=*:over_cap`. Ids are not listed (the list is unbounded and untrusted-size). |
| SD6 | Audit `reason` length cap `AUDIT_REASON_MAX = 512` bytes. Over the cap, the `withheld=` list is cut at the last whole `id:reason` item that fits, then `,+N` (N = items dropped) is appended; if `creds=` alone would exceed the cap it is cut the same way. Deterministic, unit-tested. |
| SD7 | `KeyRing::mint_until(workload, principal, creds, exp: i64)` is added to the broker crate (`mint` becomes a thin wrapper over it). The exchange mints the broker token with `exp = window.expires_at`, so its `exp` equals the stated `expires_at` EXACTLY (no second `SystemTime::now()` read). The delegation keeps its existing `mint_delegation(.., window.ttl)` and is asserted equal in tests. |
| SD8 | A `keyring.mint_until` failure after the delegation was minted fails the exchange `500 internal_error` (no partial result, no audit row, nothing returned). |
| SD9 | Order after the effective set is known: mint delegation, mint broker token, write the single success audit row, charge the success bucket, respond. An audit-write failure is `500` and returns NEITHER token. |
| SD10 | An authorizer error is audited by one verified deny row (`reason = credential_check_unavailable`, resource `service-token:<cap>`, principal, `via` `workload:<ns>/<sa>`); a failure to write THAT row is logged and the refusal still stands. It charges neither the failure bucket nor the success allowance; a retry hits the review cache (no new global take). |
| SD11 | The PUT warning for ungranted ids reads the principal's grants through `PolicyEngine::effective_grants` (no audit row) and `PermissionSet::allows(Verb::Invoke, "credential:<id>")`; it is informational only and never fails a put. |
| SD12 | The e2e vehicle's third-party target is the existing `echo-credentialed` catalog entry (go-httpbin, `/headers` echoes the stamped `demo-secret-token`); the declared-but-never-granted id is the existing `chat` entry. No new catalog entry, secret or fake upstream is added. |
| SD13 | Only the `typ`-`broker` token exists; no second route. `POST /v1/service-token` remains the one credential path (consistent with G6a SD7). |

## 3. User-visible behaviour

Operator, once per capability install (G6a steps 1-3 unchanged; step 4 is new):

```
kubeclaw-admin registry put capability --file docs-index.json    # manifest lists "credentials": ["github-api"]
kubeclaw-admin role put docs-index-role --file docs-index-role.json   # grants invoke on credential:github-api (+ whatever else)
kubeclaw-admin binding create --role docs-index-role --subject-kind user --subject svc:docs_index
```

The role file contains `{"verb": "invoke", "resource": "credential:github-api"}`
among its permissions. `github-api` must be an entry of the broker catalog
(operator-authored, `credential_ref` pointing at a Secret the BROKER mounts;
KubeClaw and the capability never see the upstream secret).

1. `put` stores the manifest. The response carries a warning for every
   declared id the principal is not (yet) granted:
   `credential "github-api" is declared but svc:docs_index holds no
   credential:github-api grant; the capability gets no broker token for it until
   an operator binds a role granting it`.
2. The pod exchanges its projected token exactly as in G6a. The reply is now

```json
{
  "token": "<delegation JWT>", "expires_in": 900, "expires_at": 1790000000,
  "broker_token": "<broker JWT>", "broker_expires_at": 1790000000
}
```

   `broker_token` / `broker_expires_at` are present only when at least one
   credential survived; otherwise the body is byte-for-byte G6a's.
3. The capability calls the third party through the broker:
   `GET <broker>/github-api/repos/...` with the broker token in the broker
   token header (`x-kubeclaw-token`, `kubeclaw_proto::TOKEN_HEADER`). The
   broker verifies the signature, the expiry and that `creds` contains
   `github-api`, then stamps the upstream secret. The capability re-exchanges
   before `expires_at` (kubelet-rotated SA token, same cadence as the
   delegation).
4. Revocation: remove the `credential:github-api` grant (or the id from the
   manifest, or `user disable svc:docs_index`, or remove `workload`): the NEXT
   exchange omits the id; an already-issued broker token works until its
   `exp` (at most 15 min). See section 12.
5. Why a credential is missing is visible in one row:
   `kubeclaw-admin audit authz --resource service-token:docs_index` shows
   `exchanged;creds=gitlab-api;withheld=github-api:not_granted`.

A capability whose manifest declares no credentials behaves EXACTLY as in
G6a: no authz call, no extra field, reason `exchanged`.

## 4. The step inserted into the exchange

G6a's order (workload-identity spec section 7.3, `gateway/exchange.rs run()`
steps 0-11). This spec inserts **step 10b**, between the live mapping (step 10)
and the mint (step 11):

| # | Step | Failure => |
|---|------|------------|
| 10 | Mapping against the LIVE database; `Mapping::Active` now also carries the manifest `credentials` (SD4) | unchanged |
| **10b** | **Credential set** (section 5). Skipped entirely when `credentials` is empty. Otherwise: cap, catalog filter, then one authorizer call per surviving id | authorizer `Err` => `503 credential_check_unavailable` (SD10); every other outcome (cap, not in catalog, mode, not granted) withholds and CONTINUES |
| 11 | Mint (section 6): delegation, then broker token iff the effective set is non-empty; ONE success audit row (section 9); charge the success bucket | mint or audit failure => `500 internal_error` (SD8, SD9) |

Because 10b sits after step 10 and step 10 runs on every exchange, the
ReviewCache (which stores only the verified username, `exchange.rs`
`ReviewCache`) can never freeze a credential decision: a grant removed after a
cached success takes effect on the very next exchange (decision 2). The
exchange keeps no cache of responses, mappings, manifests or grants.

## 5. Computing the effective credential set

### 5.1 Inputs

* `manifest_ids`: `c.credentials` from the step-10 query (SD4), a `text[]`.
* the coordinator's catalog view (`ExchangeState.catalog`, SD3).
* the service principal id from the mapping.

If `manifest_ids` is empty the whole step is a no-op: no catalog read, no
authorizer call, no audit text beyond G6a's `exchanged` (clarification (b)).
A DB or authorizer failure therefore cannot affect a capability that declares
no credentials.

### 5.2 Cap

`CREDENTIAL_CAP = 16` (a code constant, like G6a's limiter numbers). `ids` =
`manifest_ids` sorted and deduped. If the sorted-deduped count is over 16 the
result is an EMPTY effective set and `withheld = [("*", OverCap)]`; no catalog
lookup and no authorizer call happens (clarification (a), SD5). This is what
makes the audit-row bound real: the schema and the PUT enforce the cap on new
manifests, but stored manifests are never re-validated (R216), so the exchange
enforces it independently.

### 5.3 Catalog filter (decision 7)

For each id in order, mirroring `crates/coordinator/src/jobs/mod.rs
credential_ids` (a tool Job's second gate) but WITHHOLDING instead of failing:

| Catalog view | Result | Withheld reason |
|--------------|--------|-----------------|
| no entry with `entry.id == id` | withheld | `not_in_catalog` |
| entry with `destination` `Tunnel { .. }` or `Verify { .. }` | withheld | `mode_not_usable` |
| entry with `destination` `Host { .. }` or `Range { .. }` | continues to authorization | - |

`credential_ids` bails on a tunnel/verify entry (it refuses a tool call) and
deliberately ignores an absent id (catalog drift is `resolve_base_url_envs`'s
concern). The exchange differs on purpose: a capability's exchange must keep
delivering its delegation, so every non-mintable id is withheld and audited
rather than failing. It is an independent implementation (the same
duplicated-gate reasoning as `credential_ids`'s own doc comment): PUT already
rejects both kinds (`admin/registry_routes.rs validate_capability_manifest`
via `validation::unknown_credential_ids` and
`validation::tunnel_or_verify_credential_ids`), but a stored manifest predates
or outlives that check, and the catalog is static per broker start so it can
change under a stored manifest on a restart. The catalog view is the
coordinator's own startup catalog; if the broker was restarted with a
different catalog and the coordinator was not, the broker remains the final
authority (it refuses an id it does not know), which is why the filter is a
second gate, not the only one.

### 5.4 Authorization (decision 1)

For each id that survived 5.2-5.3, in sorted order, ONE call:

```rust
policy.authorize(&AuthzRequest {
    principal: PrincipalId(svc_principal_id),
    verb: Verb::Invoke,
    resource: ResourceRef(format!("credential:{id}")),
    channel: None,                                   // service mode: no channel ceiling
    via: Some(format!("capability:{capability}")),
}).await
```

(`kubeclaw_policy::AuthzRequest`, `crates/policy/src/engine.rs:6`.)

* `channel: None` is what `SqlPolicyEngine::authorize` treats as "no ceiling":
  it loads a channel ceiling only when `req.channel` is `Some` (`policy/src/sql.rs`),
  so the decision is the principal's own effective grants (own + groups). It is
  the same meaning `effective_grants` documents. `turn/tools.rs
  authorize_credential` is NOT reused: it takes a `TurnContext` and always
  passes `Some(channel)`.
* `Decision::Allow` => the id joins the effective set. `Decision::Deny` =>
  withheld `not_granted`. A disabled or deleted principal is denied by the
  engine itself (`principal is disabled or does not exist`), but step 10 has
  already refused a non-active principal, so this never occurs in practice.
* `via = capability:<cap>` (clarification (e)) is the same `via` the issued
  delegation carries (`DelegationClaims.via`), so the engine's own `authz_audit`
  rows correlate with the delegation's later gateway rows. The exchange's own
  rows keep `workload:<ns>/<sa>` (the apiserver-verified identity).
* `Err(_)` (DB error, or the engine's own audit-write failure: `authorize`
  writes its row inside the call, so a failed write IS an authorizer error;
  clarification (b)) => the whole exchange fails closed with `503
  credential_check_unavailable` (SD10): no delegation, no broker token. An
  error is a failed MEASUREMENT, never mapped to "not granted" and never
  to "granted".

Cost, stated plainly: each exchange of a capability with N surviving manifest
ids writes N engine `authz_audit` rows (N at most 16) plus the one exchange
row. They are bounded only by the success bucket (20 per minute per pair, and
the global TokenReview bucket for cache misses): at most 20 x 17 = 340 rows a
minute per capability in the worst case. Verified rows are not subject to the
unverified-audit limiter (SD9 of G6a), and none is added. A DB outage on the
authz tables fails every exchange of capabilities that declare credentials and
no others.

### 5.5 Result

```rust
struct Effective {
    creds: Vec<String>,                       // sorted, deduped, <= 16
    withheld: Vec<(String, WithheldReason)>,  // sorted by id; ("*", OverCap) when over the cap
}
enum WithheldReason { NotGranted, NotInCatalog, ModeNotUsable, OverCap }
```

`WithheldReason` renders `not_granted | not_in_catalog | mode_not_usable |
over_cap`. `creds` is non-empty exactly when a broker token is minted.

## 6. The broker token

```rust
// crates/broker/src/token.rs — new, SD7
pub fn mint_until(&self, workload: &str, principal: &str,
                  creds: &[CredentialId], exp: i64) -> anyhow::Result<String>;
// `mint(.., ttl)` = `mint_until(.., Self::expiry_secs(ttl)?)`; behaviour unchanged.
```

The exchange mints:

```rust
state.keyring.mint_until(
    &format!("capability:{capability}"),   // Claims.workload
    &principal.to_string(),                // Claims.sub: the svc principal's UUID string
    &effective.creds.iter().cloned().map(CredentialId).collect::<Vec<_>>(),
    window.expires_at,                     // == the response's expires_at
)
```

| Claim | Value |
|-------|-------|
| `sub` | the service principal's UUID string (what tool Jobs use: `principal.0.to_string()` at `jobs/k8s.rs` mint); the delegation's `sub` is the same UUID |
| `workload` | `capability:<cap>` (audit only at the broker, except the Verify gate, which requires `"coordinator"`; a verify entry is never in `creds` here anyway) |
| `creds` | the effective set (sorted, ids only) |
| `exp` | `window.expires_at` = `min(SA token exp, now + 15 min)`; the same instant the delegation encodes |
| `typ` | `broker` (`TYP_BROKER`) |

Same keyring as the delegation (the coordinator's `GatewayState.keyring`, the
active kid), same Ed25519 signature path. The broker accepts it through its
unchanged check: `proxy.rs verify_capability_token` = `keyring.verify(token)`
then `claims.creds.contains(entry_id)`; a Verify entry additionally needs
`workload == "coordinator"`. Nothing in the broker changes.

`exp` equality (decision 3): `window.expires_at` is already bounded by the SA
token's own `exp` and refused when under 5 s remain (`exchange_window`, SD10 of
G6a), so the broker token can never outlive the SA token or the delegation's
stated instant. The delegation keeps `mint_delegation(.., window.ttl)`; the
G6a `exchange_window` ponytail ceiling (a sub-second stall could move a
delegation's `exp` by one second) applies to the delegation only. Tests decode
both tokens and assert `broker.exp == expires_at == delegation.exp`.

Minting is a local Ed25519 signature: negligible cost, bounded by the success
bucket. Size: two JWTs of roughly 300-500 bytes each in a 200 response that
keeps `Cache-Control: no-store`.

## 7. Response shape

200, `Content-Type: application/json`, `Cache-Control: no-store`:

| Field | Present | Meaning |
|-------|---------|---------|
| `token`, `expires_in`, `expires_at` | always | unchanged from G6a section 7.2 |
| `broker_token` | iff `effective.creds` is non-empty | the broker JWT of section 6 |
| `broker_expires_at` | iff `broker_token` | unix seconds; always equal to `expires_at` |

The body NEVER names which ids were withheld (that is operator information in
the audit row, not capability information; a hostile capability gains nothing
from a probe oracle), never carries an empty-creds token, and carries no URLs
(decision 11: discovery of broker base URLs is the capability chart's own
configuration, section 18).

## 8. Errors

A NEW gateway `Reason` (clarification (c)), in `gateway/error.rs`:

| Variant | Status | `error.type` (Anthropic) | OpenAI type | Message (fixed) |
|---------|--------|--------------------------|-------------|-----------------|
| `CredentialCheckUnavailable` | 503 | `api_error` | `server_error` | `credential_check_unavailable: the credential check could not complete; retry` |

(The exchange renders the Anthropic shape; the OpenAI type is what `parts()`
/ `openai_type()` return for the total match, and sits in the existing
`... | TokenReviewUnavailable => "server_error"` arm.) No `Retry-After`. The
code `credential_check_unavailable` is the message prefix, as for every
other reason (`error_code()` in the vehicle reads it).

Everything the plan must touch for the new variant (all verified present in
`error.rs`): the enum; `parts()` (status/type/text, near line 197); the
`openai_type()` arm (near line 277); the status/type test table
(`the_exchange_reasons_have_fixed_texts_types_and_retry_after`, near line
332); the exhaustive numbered coverage test (`Reason::TokenReviewUnavailable
=> 33` becomes `34` for the new variant and the range check `(0..34)` becomes
`(0..35)`, near lines 762-770); and the exchange reason-vocabulary test in
`exchange.rs` (the audit `reason` strings are vocabulary; the new
`credential_check_unavailable`, `exchanged` prefix grammar and the four
withheld reasons get a test beside the existing `precheck` reason test).

No other new refusals: cap, catalog and grant outcomes are not errors, they
withhold. A refusal that already existed (invalid token, disabled principal,
rate limit) is unchanged and happens before this step.

## 9. Audit

No new table. Table `authz_audit` (`principal`, `verb` `invoke`, `resource`,
`verdict`, `reason` TEXT with no length constraint, `via`). The existing writer
`audit::insert_exchange_audit` is reused unchanged.

**One success row per exchange** (clarification (d)): resource
`service-token:<cap>`, verdict `allow`, principal the service principal,
`via` `workload:<ns>/<sa>`, and `reason`:

```
exchanged                                          # manifest declares no credentials (G6a, unchanged)
exchanged;creds=a,b                                # all survived
exchanged;creds=a,b;withheld=x:not_granted,y:not_in_catalog
exchanged;withheld=x:not_granted                   # none survived: no broker token
exchanged;withheld=*:over_cap                      # stored manifest over the cap (SD5)
```

Grammar: `exchanged` then optional `;creds=<id>(,<id>)*` (omitted when empty)
then optional `;withheld=<id>:<reason>(,<id>:<reason>)*` (omitted when empty),
ids sorted, `<reason>` one of `not_granted | not_in_catalog | mode_not_usable |
over_cap`. Ids are catalog-authored identifiers; the formatter nonetheless replaces any id containing a grammar character (`;` `,` `:` `=`) with `?` and logs it (defence in depth, unit-tested). Length cap `AUDIT_REASON_MAX = 512` bytes (SD6).

"No audit row, no token" keys on THIS row: it is written after both tokens are
minted and before the response; a write failure returns `500` and NEITHER
token (SD9), exactly as G6a's success row.

**Refusal row** for an authorizer error (SD10): verified deny, resource
`service-token:<cap>`, principal, `via` `workload:<ns>/<sa>`, reason
`credential_check_unavailable`.

**Engine rows**: the policy engine writes its own row per `authorize` call,
resource `credential:<id>`, `via` `capability:<cap>`, allow or deny (up to 16
per exchange; section 5.4 states the volume). They are the per-credential
decision record; the exchange row is the summary. Visible with
`kubeclaw-admin audit authz --resource service-token:<cap>` (summary) and
`--resource credential:<id>` (decisions) — both exact-match filters that
already exist.

The token, its hash and its claims are never logged; tracing fields for this
step are `capability`, `granted` (count), `withheld` (count).

## 10. PUT validation and warnings

`crates/proto/schemas/manifest-capability.schema.json`: the `credentials`
property gains `"maxItems": 16`:

```json
"credentials": { "type": "array", "maxItems": 16, "items": { "type": "string" } }
```

(`uniqueItems` is not added; the exchange dedupes.) The cap applies to EVERY
capability manifest, workload or legacy (one rule; a legacy capability with
more than 16 credentials is unheard of, and the cap also bounds
`mint-workload-token` manifests' drift reports). Consequences, stated:

* A PUT with more than 16 ids is `400`. The schema error is surfaced verbatim
  by `validate_capability_manifest`; the plan's test pins that the 400 body
  contains both `credentials` and `16` (the clear-message requirement of
  clarification (a)). If the schema library's message does not name them, the
  plan adds an explicit semantic check FIRST in `validate_capability_manifest`
  with the text `credentials lists N entries; at most 16 are allowed`.
* A RE-PUT of an already-stored manifest over the cap now fails the same way:
  the operator must trim it. A stored over-cap manifest keeps loading (stored
  manifests are never re-validated, R216) and gets no broker token (5.2).
* The Rust `CapabilityManifest` type is unchanged.

**Warning for ungranted ids (decision 5, SD11).** After a successful put of a
manifest with `workload` and a non-empty `credentials`, `put_capability_route`
computes the principal's grants once (`state.policy.effective_grants(
PrincipalId(svc_id))`, no audit row) and appends, per declared id (sorted,
deduped, at most 16 messages) whose `credential:<id>` is not allowed by
`PermissionSet::allows(Verb::Invoke, ..)`:

```
credential "<id>" is declared but svc:<cap> holds no credential:<id> grant; the capability gets no broker token for it until an operator binds a role granting it
```

through the existing `put_response` warnings channel (alongside
`workload_warnings`). It is informational: it never changes the status, it does
not duplicate PUT's existing 400s for unknown/tunnel/verify ids, and a failure
to read the grants downgrades to no warning plus an error log (the put already
succeeded). Capabilities without `workload` get no such warning (they have no
exchange and use `mint-workload-token`).

**PUT confers nothing.** The only conferral path is the role/binding routes.
`admin:capabilities` writes the manifest (the ceiling) but NOT the
`credential:<id>` grant. The grant routes already guard escalation: creating a
binding runs `check(&permissions)` under the role lock, the dominance guard
(`admin/escalation.rs`, `not_dominated`; verified for `subject_kind = "user"`,
which resolves `svc:<cap>` through `"user".username`, no service-kind refusal
in that arm of `store/src/rbac.rs create_binding`), so an actor cannot bind a
role granting `credential:<id>` unless their own effective grants dominate it.
That, not the manifest PUT, is where the "admin:capabilities without
admin:roles" escalation is closed. The plan includes the positive test
(`binding create --subject svc:<cap>` accepted) and the negative test below.

## 11. Schema change

Exactly one: the schema `maxItems` of section 10. **No database migration**:
`capability_manifest.credentials` is an existing `TEXT[]` column
(`0003_registry.sql`); the exchange reads it; the cap is not a column
constraint (a CHECK would reject loading existing over-cap rows on a
restore, and stored manifests are deliberately not re-validated). The store
changes are code: `WorkloadMappingRow.credentials` and the mapping SELECT
(SD4), plus `KeyRing::mint_until` in the broker crate.

## 12. Revocation story (honest)

The broker is stateless: no revocation list, no principal lookup, no DB
(`proxy.rs` checks signature, `exp`, `creds ∋ entry`). Revocation is therefore
"stop minting, wait out the residual":

| Operator action | Effect on NEW exchanges | Already-issued broker token |
|-----------------|-------------------------|-----------------------------|
| remove the `credential:<id>` grant (unbind/edit the role) | id omitted from the next exchange (cache hit included) | valid until `exp` (at most 15 min) |
| remove the id from the manifest (re-`put`) | id omitted | same |
| `user disable svc:<cap>` | exchange refused (`principal_disabled`) | same; the delegation dies immediately, the broker token does not |
| remove `workload` / delete the capability | exchange refused | same |
| `service-token rotate <cap>` | invalidates delegations (epoch), forces re-exchange | **not revoked** — the broker never sees the epoch |
| remove the id from the broker catalog (broker restart) | omitted as `not_in_catalog` after the COORDINATOR restarts too; the broker refuses it immediately on restart | refused by the broker at once (unknown entry) |

The residual window equals risk 213's (a deleted pod's SA token stays
exchangeable up to its `exp`) plus the issued token's life: at most
`15 min` after the last successful exchange. The token carries ids only; a
leaked token is a guest list for the upstream CALLS the broker would make
for that entry until `exp`, not the upstream secret. Recorded as risk 221.

**Keyring rotation (INSTALL note).** The broker token is signed with the
active kid at exchange time. Retiring a kid must wait at least 15 minutes
after the last token it signed (rotation = add the new kid as active, keep the
old one verifying, remove it after the window); retiring earlier makes
in-flight broker tokens fail at the broker (`401 invalid token`) until the
capability re-exchanges. No new behaviour: this is the same overlap rule as the
delegation token and tool-Job tokens, now documented in INSTALL section 12 for
capabilities.

## 13. Shared credentials

Grants are per service principal, tokens per capability. Two capabilities
granted `credential:github-api` each get their own token, both naming the
same entry; the broker proxies both with the same upstream secret and does not
partition rate limits or quota by `workload` (the claim is audit-only).
Documented in the author guide and INSTALL; no code. Operators who need
separate upstream quotas define two catalog entries with two secrets.

## 14. Security invariants

1. **A manifest alone confers nothing.** A token never names an id the
   principal holds no `credential:<id>` grant for; test: PUT by an
   `admin:capabilities`-only actor yields no broker token.
2. **Both ceilings apply.** `creds` = manifest ∩ grants ∩ usable catalog;
   neither side can widen the other.
3. **No stale rights.** The set is computed on every exchange after the live
   mapping; the exchange caches no response.
4. **Fail closed on the measurement.** An authorizer error never becomes
   a grant or a silent denial: it is a 503 with no tokens.
5. **No bypass of the cap.** Over-cap manifests get no token regardless of how
   they were stored.
6. **No credential for an unusable entry.** Tunnel/verify entries and unknown
   ids are never minted.
7. **Audit precedes tokens.** One exchange row, written before the response; a
   write failure returns neither token.
8. **Exp never outlives the SA token.**
9. **The response leaks nothing about withheld ids.**
10. **The token is never logged.**

## 15. Tests (three levels)

Existing G6a tests keep passing unchanged for capabilities with an empty
credentials list; modified tests are named below.

### 15.1 Unit

In `gateway/credentials.rs`:

* `plan_credentials` table: empty input => empty plan and "no-op" flag; sorted
  and deduped output; an id absent from the catalog => `not_in_catalog`; a
  `Tunnel` entry => `mode_not_usable`; a `Verify` entry => `mode_not_usable`;
  `Host` and `Range` entries pass; a mix yields each id exactly one outcome;
  16 ids pass the cap; **17 distinct ids => empty set + `("*", OverCap)` and no
  catalog lookup** (assert via a catalog that panics on lookup); **16 distinct
  ids padded to 20 by duplicates are NOT over the cap** (dedupe first); an
  empty catalog view (SD3) withholds everything `not_in_catalog`.
* The filter mirrors `credential_ids`: a parameterised test runs the same
  catalog/id table through `credential_ids` and `plan_credentials` and asserts
  that every id `credential_ids` refuses (tunnel/verify) is withheld
  `mode_not_usable` and every id it accepts that exists is either granted or
  `not_granted` (never `not_in_catalog`).
* `grant_credentials` with a fake `PolicyEngine`: all Allow => all in `creds`;
  mixed => `not_granted` ids withheld, `creds` sorted; **Err on the 3rd id =>
  the function returns `Err` and no partial `Effective`**; the recorded
  requests are EXACTLY `{principal, Invoke, "credential:<id>", channel None,
  via "capability:<cap>"}` in sorted order and the number of calls equals the
  surviving ids; zero calls for an empty plan.
* Audit formatter: every grammar case of section 9; withheld sorted by id;
  `over_cap` renders `withheld=*:over_cap`; **length cap**: 16 long ids exceed
  512 bytes => output <= 512 bytes, ends at a whole item with `,+N`, and is
  deterministic; a grammar character in an id is replaced by `?`.
* `Effective` => response body: non-empty => both fields; empty => neither
  (byte-for-byte G6a body).
* Broker token claims: `mint_until` produces `sub` = the UUID string,
  `workload` = `capability:<cap>`, `creds` = the set, `typ` = broker, `exp` =
  the argument exactly; `mint(.., ttl)` is unchanged (existing tests); the
  token verifies with `KeyRing::verify`; a `typ` delegation token is refused by
  `verify`.
* `error.rs`: `CredentialCheckUnavailable` status 503, type `api_error`, OpenAI
  `server_error`, the exact text, no `Retry-After`; the exhaustive numbered
  coverage test covers it (0..35); the exchange reason-vocabulary test pins
  the strings.
* `validation`: manifest with 16 credentials accepted, 17 => the 400 message
  names `credentials` and `16`; the PUT warning function: ungranted ids listed
  sorted, granted ones not, wildcard `credential:*` grant suppresses, an empty
  list => none.

### 15.2 Integration (real Postgres, in-process coordinator)

In `crates/coordinator/tests/workload_identity_exchange.rs` (existing G6a
harness with the fake TokenReviewer) and a new
`crates/coordinator/tests/capability_credentials.rs`:

1. **Granted**: manifest `credentials: [a, b]`, grant on `a` only, catalog has
   both => response has `broker_token` verifying to `creds == ["a"]`,
   `workload == "capability:<cap>"`, `sub` == the principal UUID, `exp ==
   expires_at == broker_expires_at == delegation exp`; the success row reads
   `exchanged;creds=a;withheld=b:not_granted`; exactly 2 engine rows
   (`credential:a` allow, `credential:b` deny) with `via capability:<cap>`.
2. **Empty manifest list**: response is G6a's (no `broker_token` key), zero
   engine rows, reason exactly `exchanged`.
3. **Nothing granted**: no `broker_token`, delegation still returned, row
   `exchanged;withheld=a:not_granted,b:not_granted`.
4. **Cache hit after grant removal**: exchange (miss) => token; remove the
   binding; exchange the SAME SA token (cache hit; assert via the fake reviewer
   call count) => no `broker_token`.
5. **Authorizer error => 503**: a policy wrapper failing `authorize` =>
   `503`, body code `credential_check_unavailable`, NO `token`, NO
   `broker_token`; one verified deny row `credential_check_unavailable`;
   **neither the failure bucket nor the success allowance is charged** (assert
   by exhausting 20 failures-free retries then a success), and a retry hits
   the review cache (global bucket not taken again).
6. **Authz audit-write failure => 503**: the engine's audit insert fails
   (e.g. an `authz_audit` trigger/rule raising) => same fail-closed result.
7. **Exchange-row audit failure => 500, neither token** (G6a's rule extended).
8. **`admin:capabilities`-only PUT confers nothing**: actor with only
   `admin:capabilities` puts a manifest declaring `a`; exchange => no
   `broker_token`; the PUT warns that `a` is ungranted. Same actor cannot
   `binding create` a role granting `credential:a` (403 from the dominance
   guard); a superuser can, after which the next exchange includes `a`.
9. **Binding to `svc:<cap>` works**: `binding create --subject-kind user
   --subject svc:<cap>` accepted; the grant takes effect on the next exchange.
10. **Withheld reasons audited**: id absent from the injected catalog =>
    `not_in_catalog`; a tunnel entry => `mode_not_usable`; a verify entry =>
    `mode_not_usable`; an ungranted id => `not_granted`; a stored manifest with
    17 ids (inserted directly via the store, bypassing PUT) => no token, row
    `exchanged;withheld=*:over_cap`, ZERO engine rows.
11. **Grant removal / manifest edit / disable**: remove the grant => next
    exchange omits it; re-`put` without the id => omits it; `user disable
    svc:<cap>` => `403 principal_disabled` (G6a), no broker token even for a
    cached SA token; remove `workload` => refused.
12. **Broker acceptance**: with a real `kubeclaw_broker::proxy` router in-process
    (the existing `proxy` test harness) and a stub upstream: the issued token is
    accepted for a granted entry (200, upstream saw the stamped credential) and
    refused for an ungranted catalog entry (`403 credential not authorized`)
    and after `exp` (`401`).
13. **PUT**: 16 ids => 201/200; 17 => 400 naming `credentials` and `16`;
    warning body lists exactly the ungranted ids (informational, status
    unchanged); a re-PUT of a manifest whose stored row is over the cap but is
    submitted with 17 => 400; legacy (non-workload) capability gets no
    warning.
14. **One success row**: exactly one `service-token:<cap>` allow row per
    exchange regardless of N; `audit authz --resource service-token:<cap>` and
    `--resource credential:<id>` return the expected rows.
15. **Shared credential**: two capabilities granted the same id each get their
    own token with their own `workload`.
16. **Docs pins** (`tests/docs_capability_credentials.rs`, like
    `docs_workload_identity.rs`): the author guide, INSTALL and PROJECT-STATE
    carry the literals (`broker_token`, `broker_expires_at`,
    `credential_check_unavailable`, `credential:<id>`, `withheld=`,
    `not_granted`, `over_cap`, `maxItems`/"at most 16", the keyring
    15-minute note, the risks).

Modified existing tests: `error.rs` exhaustive test and status table;
`exchange.rs` vocabulary test; `mint` tests untouched; G6a integration tests
keep their expectations (empty list path).

### 15.3 End to end (kind/minikube, `e2e/tests/capability_credentials.rs`)

Uses the G6a vehicle `reference/capability-external` (own namespace, own
ServiceAccount, projected token), the existing `echo-upstream` and catalog
entries (SD12), and the harness already in `e2e/tests/support`.

* Register the vehicle's manifest with `credentials: ["echo-credentialed",
  "chat"]`; bind a role granting only `credential:echo-credentialed` to
  `svc:external`.
* New vehicle tool `third_party`: exchange (real, fresh), then `GET
  <broker>/echo-credentialed/headers` with the broker token. Assert the
  upstream (go-httpbin `/headers`) echoes the stamped `demo-secret-token`
  value: the credential was injected by the broker, never held by the pod.
* New vehicle tool `third_party_denied`: the same broker token against
  `<broker>/chat/...` => `403 credential not authorized` (declared in the
  manifest, never granted, so absent from `creds`).
* Remove the grant; `third_party` re-exchanges (`reset_cache` first) and
  gets no `broker_token`; the vehicle reports `no_broker_token`; and the
  audit shows `withheld=echo-credentialed:not_granted`.
* The old token (held by the vehicle) still works until its `exp` (assert
  by `use_held`-style tool and document the residual; do not wait out 15
  minutes: the test uses the fact that the broker accepts it right away and
  that it expires by the clock in `broker_expires_at`).
* Disable `svc:external`: the exchange is refused; no broker token.
* Teardown re-uses G6a's `zz_teardown_deletes_the_capability_namespace`.

If a level genuinely does not apply: none; the feature has an HTTP exchange
(integration, e2e) and pure logic (unit).

### 15.4 Mutation checks (atomic mutate/test/restore, `touch` after restore)

Each must turn at least one named test red, then be restored:

1. Skip the authorizer (treat every id as granted) => cases 1, 3, 8 fail.
2. Authorizer `Err` mapped to `not_granted` => case 5 fails.
3. Authorizer `Err` mapped to granted => cases 5, 6 fail.
4. Remove the cap check => the 17-id unit and case 10 fail.
5. Run the cap check BEFORE dedupe => the padded-duplicates unit fails.
6. Drop the `Verify` arm of the filter => the verify case fails.
7. Skip the catalog filter => `not_in_catalog` case fails.
8. Cache the effective set per SA token => case 4 fails.
9. Pass `channel: Some(..)` instead of `None` => the recorded-request unit
   fails.
10. Use `via = workload:..` for the engine call => the recorded-request unit
    and case 1 fail.
11. Issue a token when `creds` is empty => cases 2, 3 fail.
12. Mint with `exp = now + 1h` => the exp-equality assertions fail.
13. Write the audit row but still return tokens on an audit error => case 7
    fails.
14. Charge the failure bucket on an authorizer error => case 5 fails.
15. Drop the new Reason from the error tables => the exhaustive test fails.

## 16. The reference vehicle (decision 8)

`reference/capability-external` (a throwaway vehicle per "reference adapters
are vehicles") gains: parsing of `broker_token`/`broker_expires_at` in
`exchange_outcome` (the cache holds the pair); the two tools of section 15.3
(`third_party`, `third_party_denied`) and `no_broker_token` reporting; the tool
list grows accordingly (its existing unit test `the_tool_list_names_the_tools_the_e2e_calls`
is updated); an env `KUBECLAW_BROKER_URL` already exists and is reused for the
broker proxy URL. It refreshes the broker token WITH the delegation (one
exchange yields both) and re-exchanges on `401`/`403` from the broker, the
same discipline `llm_as_service` has for the delegation.

## 17. Configuration

None new. The catalog is the file the coordinator already loads
(`KUBECLAW_CATALOG_PATH`); `with_catalog` receives the in-memory result.
`CREDENTIAL_CAP` and `AUDIT_REASON_MAX` are constants (SD3 of G6a's
reasoning: no environment variable for a number nobody tunes).

## 18. Documentation

* `docs/capability-author-guide.md` section 5h gains "Third-party
  credentials": declaring `credentials` in the manifest; the operator grant;
  the `broker_token`/`broker_expires_at` fields; where to send them
  (`x-kubeclaw-token`, `<broker>/<entry-id>/...`, the entry's `base_url_envs`
  in the capability's own chart, e.g. `GITHUB_API_BASE_URL`); refresh with the
  delegation, re-exchange on `401`/`403`; "your token names ids, never keys";
  shared credentials share upstream quota; the 16-credential cap; a missing
  credential is explained by the audit row.
* `docs/INSTALL.md` section 12: for a workload capability, grant
  `credential:<id>` to `svc:<cap>` (role file and `binding create` as above),
  define the catalog entry, verify (`audit authz --resource
  service-token:<cap>` shows `creds=`); reading the new audit grammar; keyring
  rotation must retain the old kid at least 15 minutes; the revocation table
  of section 12; `mint-workload-token` remains for legacy capabilities only.
* `docs/PROJECT-STATE.md`: a capability-credentials feature row; risks 221-226
  (section 19); the G6a note on risk 217 updated ("resolved for workload
  capabilities by G6b").
* `docs/plans/2026-10-04-v2-interface-gaps-roadmap.md`: the G6b row becomes
  "third-party credentials via the exchange" (shipped/gate notes) and a new
  G6c row carries health/readiness, mTLS, broker ingress/per-source limiter
  and the admission variant.

## 19. Accepted risks (continue PROJECT-STATE numbering; highest today is 220, verified)

* **R221. An issued broker token cannot be revoked within its life.** The
  broker is stateless; disabling the principal, removing the grant or the
  manifest entry stops NEW tokens only; the residual is at most 15 min (the
  same window as R213), and `service-token rotate` cannot shorten it. The
  token names catalog ids only.
* **R222. Each exchange of a capability with credentials writes up to 17 audit
  rows.** Up to 16 engine `authz_audit` rows plus the exchange row, bounded by
  the success bucket (20/min per pair): at most 340 rows a minute per
  capability. Accepted; retention is the operator's audit policy.
* **R223. A database outage on the authz tables fails every exchange of
  capabilities that declare credentials** (fail closed, `503
  credential_check_unavailable`); capabilities declaring none are unaffected.
* **R224. The coordinator's catalog view is startup-static.** A broker
  restarted with a different catalog and a coordinator that was not can
  disagree until the coordinator restarts; the broker is the final authority
  (it refuses unknown ids), the coordinator's filter is a second gate.
* **R225. Shared credentials share upstream quota.** The broker does not
  partition by workload; two capabilities granted one id contend for it.
* **R226. `credentials[]` is capped at 16 for every capability manifest.** A
  re-PUT of a larger stored manifest is refused until trimmed; a stored
  over-cap manifest keeps loading but gets no broker token.

Risks 212, 214 and 215 stay open and deferred (G6c).

## 20. Out of scope

Capability health/readiness, registry status, a prober, a circuit breaker
(G6c); mTLS (212); a broker ingress policy and a per-source exchange limiter
(214); a reference ValidatingAdmissionPolicy (215); broker catalog hot-reload
or a CRD for runtime catalog entries; broker-side revocation (a denylist or
epoch); credentials for in-turn capability calls; changes to tool Jobs, D0 for
tools or legacy `mint-workload-token`; base URLs in the response; per-workload
upstream quota; an admin endpoint to list "effective credentials" of a
capability (the audit row is the explanation).

## 21. Open questions

None. Every point the approved decision log left open is a marked **(spec
decision)** (SD1-SD13).

## Appendix A. Code references verified against the worktree (`v2` @ `b84126c2`, read-only)

* `crates/coordinator/src/gateway/exchange.rs`: `run()` steps 0-11;
  `classify_mapping` / `Mapping::Active { capability, principal, epoch }`
  (line ~228); `exchange_window` (`Window.ttl/expires_at/expires_in`, line
  ~265); `ExchangeState` fields (line ~594); `ReviewCache` stores the username
  only (line ~472-535); `record_verified` / `record_unverified`; success
  path mints `mint_delegation(&DelegationClaims { sub, via: "capability:<cap>",
  mode: Service, depth: 1, epoch: Some(epoch), .. }, window.ttl)` and the
  success audit reason is the literal `"exchanged"` (lines ~890-935).
* `crates/coordinator/src/gateway/error.rs`: `Reason` enum with
  `TokenReviewUnavailable` last (line 58); `parts()` (~187-200); the
  `server_error` arm (~277); the status/type test (~332-350); the exhaustive
  numbered test ends `TokenReviewUnavailable => 33` and `(0..34)` (~762-770).
* `crates/coordinator/src/gateway/mod.rs`: `GatewayState` (line ~385) has
  `policy`, `keyring`, `exchange` and NO catalog (hence SD3);
  `with_token_reviewer`, `with_exchange_clock`, `with_capabilities` hooks.
* `crates/coordinator/src/bin/kubeclaw-coordinator.rs`: the catalog is loaded
  at ~413-417 and cloned into the job runner and admin state; the gateway is
  built at ~610-625.
* `crates/store/src/registry.rs`: `WorkloadMappingRow { capability, principal,
  status, token_epoch }` and `workload_mapping` (lines ~642-682);
  `CAPABILITY_COLUMNS` includes `credentials` (line 637); migration
  `0003_registry.sql` defines `credentials TEXT[] NOT NULL DEFAULT '{}'`.
* `crates/store/src/audit.rs insert_exchange_audit(pool, principal, resource,
  verdict, reason, via)`; `authz_audit.reason` is `TEXT NOT NULL`.
* `crates/policy/src/engine.rs`: `AuthzRequest { principal, verb, resource,
  channel: Option<..>, via: Option<String> }`; `PolicyEngine::authorize` and
  `effective_grants`; `policy/src/sql.rs authorize` writes one audit row per
  call and loads a channel ceiling only for `Some(channel)`;
  `policy/src/permission.rs PermissionSet::allows(verb, resource)`.
* `crates/coordinator/src/jobs/mod.rs credential_ids` (line ~260) and
  `jobs/k8s.rs` mint (~1139-1148: `keyring.mint(&job_id,
  &principal.0.to_string(), &creds, ttl)`).
* `crates/coordinator/src/turn/tools.rs authorize_credential` (~138): takes a
  `TurnContext`, passes `channel: Some(..)`, `via: None`; not reused.
* `crates/broker/src/token.rs`: `Claims { sub, workload, creds, exp, typ }`
  (33-55); `KeyRing::mint(workload, principal, creds, ttl)` (~548);
  `expiry_secs` (~678); `sign` private; `verify` requires `typ == broker`
  (~735). `crates/broker/src/proxy.rs verify_capability_token` (~570-605).
* `crates/coordinator/src/admin/registry_routes.rs`:
  `validate_capability_manifest` (unknown + tunnel/verify credential rejection,
  `endpoint_errors`), `put_capability_route` (warnings via `put_response` and
  `validation::workload_warnings`, ~380-440), `admin/validation.rs`
  `unknown_credential_ids` / `tunnel_or_verify_credential_ids`.
* `crates/proto/schemas/manifest-capability.schema.json`: `credentials` has no
  `maxItems` today; `workload` present (G6a).
* `reference/capability-external/src/main.rs`: `exchange_outcome`,
  `run_tool` tools (`exchange`, `hold`, `use_held`, `llm_as_service`,
  `reset_cache`, `direct_llm`), env `KUBECLAW_BROKER_URL`.
* `e2e/manifests/broker-catalog-patch.yaml`: entries `echo-credentialed`
  (credential `demo-secret-token`), `chat`, `external-echo`, tunnel/verify
  entries; `e2e/tests/workload_identity.rs` helpers (`env()`, `cli`,
  `token_json`, `create_token`, `zz_teardown_...`); `e2e/manifests/capability-external.yaml`.
* `docs/PROJECT-STATE.md`: risks numbered through `220.` (verified).

## Corrections (final-fix wave)

* **C1. Setting or changing `workload` on a capability whose principal holds grants is escalation-guarded.** The
  `svc:<cap>` principal keeps its role bindings across manifest PUTs, and whichever ServiceAccount the manifest names
  inherits them at exchange. A PUT that sets or changes the `workload` pair of a capability whose `svc:<cap>` principal
  holds any effective grants therefore requires the actor's effective grants to dominate the principal's (the same
  `escalation::not_dominated` check the role and binding routes use); otherwise `403` with the `NotDominated` body
  (`actor does not hold <verb> <resource>`) and nothing is stored (no epoch bump). Removing `workload`, re-PUTting the
  same pair, or a capability whose principal holds nothing is not checked. Deleting a capability retires its principal and
  deletes its bindings, so re-creating the name inherits nothing. Supersedes the earlier statement that
  `admin:capabilities` alone may re-point `workload`.
