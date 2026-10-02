# KubeClaw v2 — `signed_webhook` verified channel scheme (PROJECT-STATE risk 97)

STATUS: PROPOSED (2026-10-01)

Base: `v2` @ `c80614fd`. Binding authority: `docs/specs/2026-09-12-v2-architecture-design.md`
(§4.5, §5). Decision log (binding, V1–V22 + assembled design, three coherence-review
rounds, round 3 `coherent: true`):
`.superpowers/sdd/gap-closure/verified-schemes-decision-log.md`. Research with
file:line facts: `verified-schemes-design-input.md` (same directory). Coherence
reviews: `verified-schemes-coherence-review.md`, `-r2.md`, `-r3.md` (same
directory) — every wiring detail below was checked against the real code in
those reviews; this spec restates their *final* conclusions only, folding
superseded rows into their replacements. Constraints:
`.superpowers/sdd/gap-closure/common-constraints.md`.

## 1. Why

PROJECT-STATE risk 97: `channel_manifest.verification` is a closed,
3-variant enum (`none`, `oidc_jwt`, `matrix_event`), each dispatched by an
exhaustive `match` in the coordinator. The rationale for keeping that set
closed (verification code auditable in one place, not adapter-supplied) is
sound and stays — but it means a Slack Events API adapter, whose proof of
authenticity is a per-request HMAC-SHA256 signature over the raw HTTP
request, has no scheme to run under except `none` (trust the adapter,
D4-capped). This spec adds `signed_webhook`: one new, parameterised
scheme that covers Slack, GitHub, and Stripe-style signed-webhook vendors
with **zero coordinator code change per vendor** — only a declarative
manifest config — while keeping the "one coordinator-owned, audited
verification function per scheme" property risk 97 was written to protect,
and keeping the broker (never the coordinator, never any workload) as the
system's only plaintext-secret holder (architecture §5).

A Slack Events API adapter becomes possible as a third-party
`reference/channel-webhook`-shaped vehicle plus a manifest — no new
coordinator code per vendor, ever.

## 2. Scope

In scope: the `signed_webhook` scheme end to end — manifest/instance
config, proto carriage, a new broker `Verify` capability, the coordinator's
verification pipeline (pre-checks, HMAC check via the broker, replay
dedupe, identity/text/conversation derivation), a minimal reference
`channel-webhook` vehicle, and D4 uncapping.

Out of scope (§9): Slack Socket Mode (no per-request proof exists; ships
under `verification: none`, already possible today); non-JSON bodies
(slash commands/interactivity); attachments on a `signed_webhook` message;
new rate limiting beyond the existing per-channel-instance quota; a
pluggable/hook-based verifier (re-opens exactly the trust question risk 97
closed — V1).

## 3. Decisions

Final values only. V-numbers are kept for traceability back to the decision
log; a row marked "(refines VN)" or "(replaces VN)" means VN's text in the
log is superseded by what's stated here.

| # | Decision |
|---|---|
| V1 | **Scheme shape:** one new `verification` value, `signed_webhook`, parameterised per channel *type* by a new `channel_manifest.verification_config` column. Covers Slack/GitHub/Stripe with no coordinator change per vendor. A generic pluggable/hook verifier was rejected — it reopens the closed-trust question risk 97 deliberately keeps closed. |
| V2+V14 | **Broker access:** the broker gains a new, narrow, coordinator-only route, `POST /verify/{entry_id}`. "Coordinator-only" is the existing `TYP_BROKER` capability-token path (no new `typ`), exactly the `matrix-verify` precedent: the coordinator mints its own `KeyRing::mint("coordinator", "coordinator", &[CredentialId(entry_id)], ttl)` and the handler additionally requires `claims.workload == "coordinator"` (a second, code-level gate `matrix-verify` doesn't have, mirroring `jobs::credential_ids`'s "defense in depth, independent of the registration check" pattern). The broker computes HMAC-SHA256 and compares in constant time, returning `{"valid": bool}` only — never the digest, never the secret. |
| V14 | **Catalog shape:** a fourth, destination-less `Destination::Verify { algorithm: String }` `oneOf` arm (schema: `algorithm` is `const: "hmac_sha256"`). Carries the shared `CatalogEntry.credential_ref` (required by the Verify arm's JSON shape) but no `host`/`port`/`cidr`/`ports`/`tunnel_host`/`tunnel_port`/`scheme`/`position`/`base_url_envs`/`websocket` — a verify secret has no upstream to dial. A `Verify` entry can never be proxied (two exhaustive `Destination` matches in `proxy.rs` gain a refusal arm) or minted into a tool's token (`jobs::credential_ids` gains the same refusal `Destination::Tunnel` already gets). `find_catalog_drift` gains a fourth reference-site scan: every `channel_instance.verification_credential` must name an existing `Verify`-kind catalog entry. |
| V3 | **What the adapter forwards:** the raw request. `Inbound` gains `signed_request { bytes body; map<string,string> headers }` (header names already lower-cased by the adapter). The HMAC is computed over the raw body — any re-serialisation would break verification. |
| V4+V15 (final, credential moved to instance by V15) | **Config grain:** TYPE-grain `channel_manifest.verification_config` (JSONB, required iff `verification = 'signed_webhook'`) holds the vendor *shape*: `signature_header`, `signature_prefix`, `timestamp_header`, `basestring_template` (placeholders `{timestamp}`/`{body}` only), `max_skew_secs` (default 300, max 900), `identity.{subject_pointer,namespace_pointer}`, `text_pointer`, `conversation_pointer`, optional `thread_pointer`, `guards`. INSTANCE-grain: two new nullable `channel_instance` columns, `verification_credential` (the per-install signing secret — a broker `Verify` entry id) and `verification_namespace` (the expected namespace value, e.g. a Slack `team_id`). Both required by the admin API whenever the instance's type's manifest has `verification = 'signed_webhook'`; the coordinator refuses to start ingest for such an instance missing either. **Ruling R-SW5:** `basestring_template` must contain both `{timestamp}` and `{body}` (validated by the admin registry route) — without both, the signed content or timestamp would be unauthenticated (see §4.1 for the full rationale). |
| V5→V16 (replaces V5) | **Replay:** reuses the existing `inbound_seen`/`dedupe_key()` mechanism (no new table), with a new `SignedWebhook` arm computing `dedupe_key = sha256(verification_credential ‖ signature)`. The timestamp-window check runs before dedupe. `inbound_seen`'s existing non-transactional semantics (compensating `release_inbound_seen` on a pre-turn failure) apply unchanged. |
| V6+V17 | **Identity:** `provider = "channel:<instance_id>"` (required by `store::identity::require_channel_provider`), `subject = "{namespace}:{subject}"` (both pulled from the *verified* body via `identity.namespace_pointer`/`identity.subject_pointer`) — never from anything the adapter claims. A missing/non-string pointer fails closed. |
| V7 | **Message text:** always `text_pointer`'s value from the verified body — the adapter's own `Inbound.text` is ignored for this scheme. Attachments are refused outright (an explicit rejection, not silent dropping) — a compromised adapter must not be able to pair genuinely-signed identity/text with forged attachments or forged text. |
| V8+V18 | **Non-message events / bot loops:** `verification_config.guards` takes three lists — `require_equals: [{pointer, value}]`, `require_present: [pointer]`, `require_absent: [pointer]` — checked on the verified body. A guard failure is a clean, designed refusal (not an accidental side effect of V6's fail-closed pointer extraction). |
| V9 | **D4:** `kubeclaw_policy::is_unverified`'s allow-list gains `"signed_webhook"` — purely additive, same shape as adding `matrix_event` was. |
| V10 | **Socket Mode:** stays `verification: none`, fully D4-capped — no per-request proof exists to verify, so there is no "weaker verified" tier for it. Documented, not built. |
| V11 | **Body format:** JSON only in this milestone. A non-JSON body is refused at verification (YAGNI — the Events API is JSON). |
| V19 | **Bounds and adapter contract:** the adapter forwards *every* header it received (up to 64 entries, ≤16 KiB summed key+value bytes) plus the raw body (≤1 MiB) — the coordinator alone selects which headers it needs via `verification_config`, so a third-party adapter needs zero scheme knowledge. Over any bound ⇒ refused before any JSON parse or broker call. Rate limiting is the existing per-channel-instance quota, unchanged (accepted as a second-order gap by V22/risk 106 — it runs inside the turn loop, i.e. after verification). |
| V20 | **One secret, one instance:** a new partial `UNIQUE` index, `channel_instance_verification_credential_idx`, on `channel_instance(verification_credential) WHERE verification_credential IS NOT NULL`. The admin API maps the resulting `23505` to `409 Conflict`. This closes the cross-instance replay hole *by construction*: a captured, genuinely-signed request can only ever verify against the one instance whose config names that credential — V16's credential-scoped dedupe key is then complete, not merely narrowed. Two real installs (staging/prod) need two Slack apps/secrets — documented (§10). |
| V21 | **Conversation/thread attribution:** derived from the verified body, never the adapter's bare claim. `verification_config.conversation_pointer` is required; optional `thread_pointer`. Formula (§4): `derived = thread_pointer resolves ? "{channel}:{thread}" : "{channel}"`, where `channel` = `conversation_pointer`'s value. The adapter's own `Inbound.conversation_ref` must equal `derived` exactly, or the message is refused (`conversation_mismatch`) — mirrors `matrix_event`'s `WrongRoom` cross-check. The reply still routes through the existing, unchanged outbound path (`conversation_ref` round-trips as an opaque string either way). |
| V22 | **Check ordering / flood cost:** cheap pre-checks (size bounds, config load, required headers present, JSON parse, timestamp skew, namespace pin, guards, attachments-absent, conversation cross-check) run *before* the broker round-trip. The HMAC check (one broker call) runs last, before identity/text extraction. Accepted as risk 106 (§8): an authenticated adapter session can still make the coordinator spend one broker round-trip per syntactically-plausible garbage POST — no new rate limiting added in this milestone. |

## 4. Exact formats

### 4.1 `channel_manifest.verification_config` (JSON Schema)

New property on `crates/proto/schemas/manifest-channel.schema.json`, plus
`verification`'s enum widened to 4 values and an `if/then/else` making the
property required iff `verification == "signed_webhook"` (and *forbidden*
otherwise, matching every other scheme's "no config" shape):

```json
{
  "verification": { "enum": ["none", "oidc_jwt", "matrix_event", "signed_webhook"] },
  "verification_config": {
    "type": "object",
    "required": ["signature_header", "timestamp_header", "basestring_template",
                 "identity", "text_pointer", "conversation_pointer"],
    "additionalProperties": false,
    "properties": {
      "signature_header":   { "type": "string", "minLength": 1 },
      "signature_prefix":    { "type": "string", "default": "" },
      "timestamp_header":    { "type": "string", "minLength": 1 },
      "basestring_template": { "type": "string", "minLength": 1 },
      "max_skew_secs":       { "type": "integer", "minimum": 1, "maximum": 900, "default": 300 },
      "identity": {
        "type": "object",
        "required": ["subject_pointer", "namespace_pointer"],
        "additionalProperties": false,
        "properties": {
          "subject_pointer":   { "type": "string", "pattern": "^/" },
          "namespace_pointer": { "type": "string", "pattern": "^/" }
        }
      },
      "text_pointer":         { "type": "string", "pattern": "^/" },
      "conversation_pointer": { "type": "string", "pattern": "^/" },
      "thread_pointer":       { "type": "string", "pattern": "^/" },
      "guards": {
        "type": "object",
        "additionalProperties": false,
        "properties": {
          "require_equals": {
            "type": "array", "default": [],
            "items": {
              "type": "object", "required": ["pointer", "value"],
              "additionalProperties": false,
              "properties": {
                "pointer": { "type": "string", "pattern": "^/" },
                "value":   { "type": "string" }
              }
            }
          },
          "require_present": { "type": "array", "default": [], "items": { "type": "string", "pattern": "^/" } },
          "require_absent":  { "type": "array", "default": [], "items": { "type": "string", "pattern": "^/" } }
        }
      }
    }
  }
}
```
Top-level `if`/`then`/`else`:
```json
"if":   { "properties": { "verification": { "const": "signed_webhook" } } },
"then": { "required": ["verification_config"] },
"else": { "not": { "required": ["verification_config"] } }
```

Pointers are RFC 6901 JSON Pointers (shape-checked only — `^/` — by the
schema; semantic validity, and a missing/non-string value, are checked at
request time and fail closed). `basestring_template`'s placeholder
restriction (only literal `{timestamp}`/`{body}`, and **both required**,
each at least once) is **not** schema-level (regex-validating a template
language in JSON Schema is the wrong tool for it, matching this codebase's
existing "schema for shape, Rust for semantic validation" split — e.g.
`validate_ranges`, `validate_websocket_position`): it is checked in Rust at
channel-manifest registration time (`admin::registry_routes`), rejecting
any `{...}` substring that isn't exactly one of the two recognised
placeholders, *and* rejecting a template that omits either one. Why both
are mandatory, not merely permitted (R-SW5): without `{body}` in the
basestring, the HMAC the broker computes (§4.6, consumed by Task 5) proves
nothing about the request's content — a captured, validly-signed envelope
could be replayed with an arbitrary body substituted in; without
`{timestamp}`, the `timestamp_header` value is never covered by the
signature itself, so a forged timestamp header could be paired with a
genuine signature to bypass the skew/replay-window check (§4.1's
`max_skew_secs`, §5 step 5) entirely.

### 4.2 `channel_instance` new columns

```sql
ALTER TABLE channel_instance ADD COLUMN verification_credential TEXT;
ALTER TABLE channel_instance ADD COLUMN verification_namespace TEXT;
CREATE UNIQUE INDEX channel_instance_verification_credential_idx
    ON channel_instance (verification_credential)
    WHERE verification_credential IS NOT NULL;
```
`manifest-channel-instance.schema.json` gains two new **optional** string
properties (`verification_credential`, `verification_namespace`,
`minLength: 1`) — the schema cannot itself express "required iff this
instance's `type` has `verification = 'signed_webhook'`" (that needs a
cross-table join the JSON schema has no access to); the admin route
(`admin::channel_instance_routes::put_channel_instance_route`) performs
that check in Rust, after looking up the type's manifest, returning `400`
if either is missing on a `signed_webhook`-typed instance.

### 4.3 Migration `0024_signed_webhook_verification.sql` (next free number)

```sql
-- crates/store/migrations/0024_signed_webhook_verification.sql
--
-- Risk 97 gap-closure: adds `signed_webhook` as a fourth, parameterised
-- channel_manifest.verification scheme (docs/specs/2026-10-01-v2-signed-
-- webhook.md). Additive only -- every existing none/oidc_jwt/matrix_event
-- row, and every existing channel instance, is unaffected; no backfill.
--
-- verification_config is TYPE-grain: the vendor shape shared by every
-- real-world install of that channel type. The iff-CHECK mirrors 0014's
-- own "required exactly when a condition holds" shape as one boolean-
-- equality CHECK rather than two one-directional ones.
ALTER TABLE channel_manifest ADD COLUMN verification_config JSONB;
ALTER TABLE channel_manifest DROP CONSTRAINT channel_manifest_verification_check;
ALTER TABLE channel_manifest ADD CONSTRAINT channel_manifest_verification_check
    CHECK (verification IN ('none','oidc_jwt','matrix_event','signed_webhook'));
ALTER TABLE channel_manifest ADD CONSTRAINT channel_manifest_verification_config_check
    CHECK ((verification = 'signed_webhook') = (verification_config IS NOT NULL));

-- verification_credential/verification_namespace are INSTANCE-grain: the
-- per-install signing secret (a destination-less broker Verify catalog
-- entry id) and the expected namespace value (e.g. a Slack team_id).
-- "Required iff this instance's type is signed_webhook" is enforced by
-- the coordinator (admin write path + ingest refusal), not a CHECK here
-- -- a CHECK cannot join against channel_manifest.
ALTER TABLE channel_instance ADD COLUMN verification_credential TEXT;
ALTER TABLE channel_instance ADD COLUMN verification_namespace TEXT;

-- One signing credential names at most one instance (V20): closes the
-- cross-instance replay hole by construction -- a captured, genuinely-
-- signed request can only ever verify against the one instance whose
-- config names that credential. Partial so every NULL (every non-
-- signed_webhook instance) is exempt.
CREATE UNIQUE INDEX channel_instance_verification_credential_idx
    ON channel_instance (verification_credential)
    WHERE verification_credential IS NOT NULL;
```

### 4.4 Proto addition (`crates/proto/proto/kubeclaw/channel/v1/channel.proto`)

```proto
message SignedRequest {
  bytes body = 1;
  map<string, string> headers = 2;  // header names already lower-cased by the adapter
}

message Inbound {
  string conversation_ref = 1;
  string native_identity = 2;
  string text = 3;
  repeated AttachmentRef attachments = 4;
  string reply_to = 5;
  string idempotency_key = 6;
  int64 ts = 7;
  bytes signed_payload = 8;
  SignedRequest signed_request = 9;   // new, additive (proto3 field addition is wire-compatible)
}
```
Bounds (enforced in Rust, not the wire format): `signed_request.body.len() ≤ 1_048_576`
(1 MiB); `signed_request.headers.len() ≤ 64`; `Σ(key.len()+value.len()) ≤ 16_384`
(16 KiB). Any breach is refused before JSON parsing or any broker call.

### 4.5 Verify catalog entry (`crates/proto/schemas/catalog.schema.json`, 4th `oneOf` arm)

```json
{
  "type": "object",
  "required": ["id", "algorithm", "credential_ref"],
  "additionalProperties": false,
  "properties": {
    "id":        { "type": "string", "pattern": "^[a-z0-9-]+$" },
    "algorithm": { "const": "hmac_sha256" },
    "credential_ref": {
      "type": "object",
      "required": ["kind", "name", "key"],
      "additionalProperties": false,
      "properties": {
        "kind": { "const": "Secret" },
        "name": { "type": "string", "minLength": 1 },
        "key":  { "type": "string", "minLength": 1 }
      }
    }
  }
}
```
Rust: `Destination::Verify { algorithm: String }` — a fifth... *fourth* variant on
the existing `#[serde(untagged)]` `Destination` enum. `algorithm` is
schema-pinned to `"hmac_sha256"`, so no Rust-level enum is needed for a
single-member closed set (the schema is the gate, same as every other
`const` in this file). `credential_ref` lives on the shared `CatalogEntry`
struct (unchanged) — the Verify arm's `required: ["credential_ref"]` makes
it always `Some` at runtime for this variant, documented, not type-enforced
(the field stays `Option<SecretRef>` because it's shared across all four
`Destination` variants).

### 4.6 Broker `POST /verify/{entry_id}`

Request body:
```json
{ "message": "<base64, standard alphabet, padded>", "signature": "<lowercase hex>" }
```
Response (200):
```json
{ "valid": true }
```
Auth: `x-kubeclaw-token` header, a `TYP_BROKER` capability token whose
`claims.creds` names `entry_id` **and** whose `claims.workload ==
"coordinator"` (the second gate V14 adds beyond the Matrix precedent).
Failure modes: `401` no/invalid token; `403` token doesn't name `entry_id`,
or `workload != "coordinator"`, or the entry is not `Verify`-kind; `404` no
catalog entry with that id; `400` `message`/`signature` isn't
valid base64/hex; `502` secret-store read failure. Every refusal is one
`audit_line` (existing broker convention) — principal, `entry_id`,
`dest = "verify"`, `"denied"`; a successful round trip (token valid, entry
resolved) is one `"allowed"` line regardless of the computed `valid`
true/false — the broker's job is granting *access to compute*, not judging
the verdict, and the verdict itself is never logged or returned beyond the
bare bool.

### 4.7 `conversation_ref` formula (V21, closing round 3's one open gap)

```
channel = verification_config.conversation_pointer's value in the verified body
derived = verification_config.thread_pointer is absent, or its pointer
          does not resolve in this body  ⇒  channel
        = otherwise                      ⇒  "{channel}:{thread}"
```
The adapter's `Inbound.conversation_ref` must equal `derived` byte-for-byte
or the message is refused (`conversation_mismatch`). A third-party adapter
author must reconstruct this exact string; getting it wrong always fails
closed (refusal), never silently misattributes.

### 4.8 Audit reasons (structured `tracing::error!` field, matching every existing scheme — no new DB table)

`body_too_large`, `too_many_headers`, `headers_too_large`, `missing_header`,
`not_json`, `bad_timestamp`, `skew`, `config_invalid`, `namespace_mismatch`,
`guard`, `attachments_not_supported`, `missing_pointer`, `pointer_not_string`,
`conversation_mismatch`, `broker_verify_failed`, `signature_invalid`.

Final-review fix: `bad_timestamp` is distinct from `skew` -- the timestamp
header's value failing to parse as an integer at all (`bad_timestamp`) is a
different failure mode than a value that parsed fine but landed outside
`max_skew_secs` (`skew`, a genuine stale/replayed delivery or clock drift).

## 5. The verification pipeline (coordinator)

New module `crates/coordinator/src/auth/signed_webhook.rs`, sibling to
`auth/matrix.rs`/`auth/oidc.rs`. `verify_signed_webhook(deps, instance_id,
inbound) -> Result<VerifiedSignedWebhook, SignedWebhookReject>`, called
from a new `Verification::SignedWebhook` arm in
`channel::handle_inbound_body`'s existing dispatch `match`, in this fixed
order (V22):

1. **Attachments:** `!inbound.attachments.is_empty()` ⇒ `AttachmentsNotSupported`.
2. **Presence + size:** `signed_request` absent ⇒ `ConfigInvalid`; body/header
   bounds (§4.4) ⇒ `BodyTooLarge`/`TooManyHeaders`/`HeadersTooLarge`.
3. **Load config:** join `channel_instance` ⋈ `channel_manifest` for
   `verification_config`, `verification_credential`, `verification_namespace`
   — any NULL where required ⇒ `ConfigInvalid`.
4. **Required headers present:** `signature_header`/`timestamp_header`
   missing from `signed_request.headers` ⇒ `MissingHeader`; signature value
   not prefixed by `signature_prefix` ⇒ `SignatureInvalid`.
5. **Timestamp skew:** the timestamp header value failing to parse as an
   integer ⇒ `BadTimestamp`; once parsed, `|now_secs() - timestamp| >
   max_skew_secs` ⇒ `Skew`.
6. **JSON parse:** body isn't valid JSON ⇒ `NotJson`.
7. **Namespace pin:** extracted `namespace_pointer` value ≠ the instance's
   `verification_namespace` ⇒ `NamespaceMismatch`.
8. **Guards:** `require_equals`/`require_present`/`require_absent`, any
   failing ⇒ `GuardFailed`.
9. **Conversation cross-check (§4.7):** mismatch ⇒ `ConversationMismatch`.
10. **Broker HMAC call (the one network round trip, run last):** build
    the basestring from `basestring_template` (`{timestamp}`→the raw
    timestamp header value, `{body}`→the raw body bytes, UTF-8-lossy for a
    `{}`-templated string); `SignedWebhookVerifier::verify(credential,
    basestring, signature)` → `broker_verify_failed` on a transport/non-2xx
    failure, `SignatureInvalid` on `valid: false`.
11. **Identity + text extraction (only now, post-authenticity):**
    `identity.subject_pointer`/`text_pointer` missing or non-string ⇒
    `MissingPointer`/`PointerNotString`. `provider = "channel:<instance_id>"`,
    `subject = "{namespace}:{subject}"`, resolved via the existing
    `resolve_principal` (link-only, falls back to `ANONYMOUS_PRINCIPAL` —
    same shape as `none`/`matrix_event`, never auto-provisioned).

`VerifiedSignedWebhook { principal, text, verification_credential, signature }`
feeds: the principal (as today); `text` **replaces** `inbound.text` for this
turn only (V7); `verification_credential`+`signature` feed
`dedupe_key()`'s new `SignedWebhook` arm (`sha256_hex(credential ‖
signature)`, whose uniqueness is now sound per V20); `inbound.conversation_ref`
is used unchanged for `load_or_create_conversation` (already proven equal
to the derived value in step 9).

`SignedWebhookVerifier` (same module) mirrors `auth::matrix::MatrixVerifier`
exactly: `broker_base_url: String` (the broker's bare base, e.g.
`http://broker...:8443` — *not* a catalog-id-suffixed path, since
`entry_id` varies per instance, unlike Matrix's one fixed
`matrix-verify` id), `http: reqwest::Client` (10s timeout, no redirects),
`keyring: Option<KeyRing>` (same test-ergonomics shape as Matrix's). New
`TurnDeps.signed_webhook: Option<Arc<SignedWebhookVerifier>>` field, `None`
when `KUBECLAW_BROKER_VERIFY_BASE_URL` is unset — a `signed_webhook`
channel is then refused with `ConfigInvalid`, the same fail-closed shape
`oidc`/`matrix: None` already have.

## 6. Tests

**Unit** (`crates/coordinator/src/auth/signed_webhook.rs`,
`crates/broker/src/catalog.rs`, `crates/policy/src/sql.rs`): basestring
template building (`{timestamp}`/`{body}` substitution, an unrecognised
placeholder rejected); RFC 6901 pointer extraction (present/absent/wrong
JSON type); skew boundary (exactly at `max_skew_secs`, one second over);
guard grammar (`require_equals`/`require_present`/`require_absent`, each
with a positive control); `dedupe_key()`'s new arm (`sha256(credential ‖
signature)`, deterministic); `conversation_ref` formula (with/without
`thread_pointer`, mismatch refused with a positive control for the match
case); `Verify` catalog entry parses, `algorithm` const-rejects any other
value, `CatalogEntry::auth_required()` is `true` for it (mirrors the
existing `Range`-always-true assertion), a mixed Verify+Host entry is
rejected at schema load (mirrors the existing mixed-shape test);
`is_unverified(Some("signed_webhook"))` is `false`, with
`is_unverified(Some("none"))` kept as the positive control.

**Broker integration** (`crates/broker/tests/`): `POST /verify/{entry_id}`
accepts a correct signature (positive control) and refuses a wrong one
(`valid: false`, still `200`); refuses a token whose `workload != "coordinator"`
(403) with a positive control for `workload == "coordinator"`; refuses a
token not naming `entry_id` (403, reusing `verify_capability_token`'s
existing test shape); a `Verify` entry can never be proxied via the
ordinary `/<id>/<path>` route (mirrors the existing Tunnel-refusal test);
`jobs::credential_ids` refuses a tool manifest naming a `Verify` entry
(mirrors the existing Tunnel test, with its own positive control).

**Coordinator integration** (real Postgres testcontainer,
`crates/coordinator/tests/`): a correctly-signed request ingests with the
identity/text/conversation derived from the verified body (positive
control for every negative below); a bad signature is refused
(`signature_invalid`); a stale timestamp is refused (`skew`); a replayed
signature (same request sent twice) is refused the second time
(`inbound_seen` dedupe — the mutation check below proves this is load-
bearing); a request whose namespace doesn't match the instance's
`verification_namespace` is refused (`namespace_mismatch`) even though the
signature itself is valid for a *different*, real instance sharing no
secret with this one (proves V20's uniqueness closes the cross-instance
hole); a missing required pointer is refused (`missing_pointer`); a
mismatched `conversation_ref` claim is refused (`conversation_mismatch`);
a `require_absent`-guarded bot event is refused (`guard`); a message
carrying attachments is refused (`attachments_not_supported`); a
`signed_webhook` channel is **not** D4-capped (positive control: a sibling
`none`-verification channel *is* still capped, proving the allow-list
widening is specific to this scheme, not a general loosening).

**E2E** (`e2e/tests/signed_webhook.rs`, compile-checked per this repo's
convention — not run by the implementer): a minimal
`reference/channel-webhook` vehicle forwards raw inbound HTTP requests
verbatim (body + all headers) over the gRPC channel link. The test signs a
Slack-event-shaped JSON body with a known HMAC secret (a fake Slack
signer helper), seeds that secret as a `verify_only` broker `Verify`
catalog entry, registers a `signed_webhook` channel type + instance
naming it, and POSTs the signed request at the vehicle's HTTP listener.
Positive: the reply round-trips to the linked user's conversation.
Negatives, each its own test: tampered body (one byte flipped after
signing); stale timestamp (signed with a timestamp outside the skew
window); replay (the identical signed request POSTed twice); foreign-team
(a body whose `team_id` doesn't match the instance's
`verification_namespace`, even though the signature itself is valid — a
second instance/secret pair proves this, not a tampered namespace value);
bot message (a body with `/event/bot_id` present, refused by
`require_absent`); conversation-mismatch (the vehicle sends an
`Inbound.conversation_ref` that doesn't match the signed body's own
`channel`).

**Mutation checks** (temporarily break the guard, confirm the targeted
test fails, restore): skip the HMAC check entirely (bad-signature test
must now pass, i.e. wrongly accept) → restore; skip the `inbound_seen`
insert for `signed_webhook` → replay test wrongly accepts; take `text`
from `inbound.text` instead of the verified body's `text_pointer` → no
test currently distinguishes this without a dedicated "adapter lies about
text, verified body says something else" fixture, which the plan adds
specifically to make this mutation observable; skip the namespace pin →
foreign-team test wrongly accepts; skip the conversation cross-check →
conversation-mismatch test wrongly accepts; skip the `require_absent`
guard → bot-message test wrongly accepts.

## 7. Accepted risks (continuing PROJECT-STATE §4 numbering from 103)

103. **Shared-secret ceiling.** `signed_webhook`'s trust is only as strong
     as the broker-held signing secret: anyone who can get the broker to
     compute an HMAC against a given `Verify` credential on their behalf
     can mint identities within that instance's namespace. This is
     inherent to shared-secret webhook signing (Slack/GitHub/Stripe all
     work this way) — there is no public-key alternative for this vendor
     family. Scoped by the existing capability-token discipline: only the
     coordinator itself (`workload == "coordinator"`) can ever call
     `/verify/{entry_id}` at all.
104. **JSON-only bodies.** A non-JSON signed webhook body (e.g. a Slack
     slash-command's form-encoded body) is refused outright; no
     form-encoded support in this milestone.
105. **No attachments.** Any `signed_webhook` message carrying attachments
     is refused outright with an explicit error; attachment support for
     this scheme is deferred.
106. **Flood cost before authentication.** Cheap pre-checks run before the
     one broker round trip, but an already-authenticated adapter session
     can still make the coordinator spend one HMAC round trip per
     syntactically-plausible garbage POST. No new rate limiting is added
     in this milestone beyond the existing per-channel-instance quota
     (which runs inside the turn loop, after verification).
107. **Socket Mode / no-per-request-proof transports stay unverified.**
     A Slack Socket Mode (or any similar) adapter has no per-request
     artifact to independently check, so it ships under `verification:
     none`, fully D4-capped — this milestone adds no "weaker verified"
     tier for it, and none is possible without a genuine per-request
     proof.

## 8. Out of scope

Slack Socket Mode verification (§7, risk 107 — no proof exists); non-JSON
bodies (risk 104); attachments on this scheme (risk 105); new rate
limiting (risk 106); a pluggable/hook verifier architecture (V1 — reopens
risk 97's closed-set question); supporting two `channel_instance` rows
sharing one signing secret (V20 forbids this by construction, documented
in §10, not a feature gap).

## 9. Docs

**Architecture spec §4.5 amendment** (same "Amended YYYY-MM-DD" style as
the existing D4 amendment in that section):

> **Amended 2026-10-01** (this spec): a fourth scheme, `signed_webhook`,
> covers shared-secret, per-request-signed webhook vendors (Slack, GitHub,
> Stripe-style). Unlike `oidc_jwt` (public-key) or `matrix_event`
> (re-fetch from source of truth), the coordinator verifies a keyed HMAC —
> computed by the broker, never the coordinator — over the raw request the
> adapter relayed. Parameterised per channel *type* (`verification_config`)
> and per channel *instance* (`verification_credential`,
> `verification_namespace`), it still adds no coordinator code per vendor:
> a new vendor is a manifest, not a `match` arm. Risk 97 is RESOLVED for
> this scheme family; the closed-set rationale is kept for any future
> proof type that doesn't fit this shape (e.g. a hardware-attested
> signature).

**PROJECT-STATE §4:** risk 97 — RESOLVED for `signed_webhook` and the two
existing cryptographic schemes; a genuinely new cryptographic *shape*
(not covered by HMAC-over-templated-basestring) still needs a coordinator
code change, which is the residual, intentional half of the risk. New
accepted risks 103–107 (§7).

**Adapter-author note** (new section in the channel adapter docs,
alongside the existing `none`/`oidc_jwt`/`matrix_event` guidance): a
complete, worked Slack manifest pair.

Channel manifest (`kubeclaw-admin channel put`):
```json
{
  "type": "slack",
  "image": "example.com/channel-webhook@sha256:<64 hex>",
  "credential_mode": "local",
  "verification": "signed_webhook",
  "allowed_entries": [],
  "features": { "streaming": false, "attachments": false, "threads": true, "reactions": false, "max_message_bytes": 65536 },
  "verification_config": {
    "signature_header": "x-slack-signature",
    "signature_prefix": "v0=",
    "timestamp_header": "x-slack-request-timestamp",
    "basestring_template": "v0:{timestamp}:{body}",
    "max_skew_secs": 300,
    "identity": { "subject_pointer": "/event/user", "namespace_pointer": "/team_id" },
    "text_pointer": "/event/text",
    "conversation_pointer": "/event/channel",
    "thread_pointer": "/event/thread_ts",
    "guards": {
      "require_equals":  [ { "pointer": "/type", "value": "event_callback" },
                            { "pointer": "/event/type", "value": "message" } ],
      "require_present": [ "/event/user", "/event/text" ],
      "require_absent":  [ "/event/bot_id", "/event/subtype" ]
    }
  }
}
```

Channel instance (`kubeclaw-admin channel-instance put`), after the
operator has registered the broker `Verify` catalog entry
`slack-prod-signing-secret` naming the real Kubernetes Secret holding the
app's Slack signing secret:
```json
{
  "id": "slack-prod",
  "type": "slack",
  "config": {},
  "verification_credential": "slack-prod-signing-secret",
  "verification_namespace": "T0123456"
}
```
A second, separate Slack app/install (e.g. staging) needs its own signing
secret, its own `Verify` catalog entry, and its own `channel_instance` row
— V20's uniqueness forbids two instances sharing one secret, which matches
how Slack itself issues one signing secret per app.
