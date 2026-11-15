# KubeClaw v2 — device-bound channel identity (interface gap G7)

STATUS: Approved for implementation. User decision (2026-10-09, verbatim): "Yes their own trust levels" — option A (`adapter_attested` + protected `attested-ceiling`). Implementation proceeds on `feat/device-bound-identity`; the reference device vehicle stands in for the third-party adapter. Approved decision log: auto-develop round 2 (round 1 rejected, round 2 approved, 2026-10-09). Base: `v2` @ `7259b2a7` (G6c merged). Roadmap: `docs/plans/2026-10-04-v2-interface-gaps-roadmap.md` (G7 row line 42: "design study"; line 52: "G7 is a design study, not code, until a third party needs it"). No product code, no migration and no proto change ships with this document.

Binding authority: `docs/specs/2026-09-12-v2-architecture-design.md` (trust tiers), `docs/specs/2026-09-29-v2-unverified-ceiling.md` (U1-U9, which this study generalises), `docs/channel-adapter-guide.md` (the adapter contract), the channel verification schemes (migration 0014, M2d, signed-webhook spec `docs/specs/2026-10-01-v2-signed-webhook.md`), G5a turn control (`docs/specs/2026-10-05-v2-turn-control.md`).

## 1. The decision for the user

**Decided 2026-10-09: option A.** The user answered "Yes their own trust levels".

**One question; everything else in this study is mechanical once it is answered.**

**In plain language.** Either way, Signal users are anonymous (conversation only, no tools) until they are linked to an account. Option A gives device-bound channels their own permission cap; option B keeps them sharing IRC's. Nothing gets more powerful by choosing A: its cap starts empty. Choosing A also makes the bot refuse group chats by default (no tools, no replies, in groups); B has no such rule.

> Is a middle trust tier acceptable: a new verification value `adapter_attested`, meaning "this channel's adapter is the transport's cryptographic endpoint and asserts who the sender is; KubeClaw trusts only the adapter's own channel credential", capped by its own protected role `attested-ceiling` (seeded empty, so it starts exactly as restricted as `none`)? Or should device-bound channels (Signal and the like) stay `verification: none` and share the one install-wide `unverified-ceiling` with IRC?

**Why it is a question at all.** Every verified scheme today (`oidc_jwt`, `matrix_event`, `signed_webhook`) has a third party the coordinator itself consults: a JWKS, a homeserver, a shared HMAC secret held by the broker. A device-bound transport has none. The adapter holds the end-to-end keys and decrypts; the coordinator cannot check the sender's identity against anything. Today the only honest manifest value is `none`: every Signal user is anonymous (zero tools) until an operator runs `link-identity` for each account id, and once linked is capped by the single `unverified-ceiling` that IRC also uses (widening it for Signal widens it for IRC: accepted risk R2 of the unverified-ceiling spec). That is safe and blunt. The question is whether KubeClaw should name the difference ("transport-authenticated, adapter-attested") and let the operator size its cap separately.

**Options.**

| | A. Add `adapter_attested` + `attested-ceiling` (recommended) | B. Stay `none` |
|---|---|---|
| Trust statement | The adapter is trusted to say who the sender is, within a separately administrable protected cap | Same trust, but expressed as "unverified" and sharing IRC's cap |
| Caps | Two protected roles: `unverified-ceiling`, `attested-ceiling`, each seeded empty, bind-refused, no admin bypass | One |
| Signal vs IRC | Independently sized | One ceiling for both; widening one widens the other |
| What the cap means to a capability | Claim `channel_trust: "attested"`, `channel_verified: false` | `channel_trust: "unverified"` |
| Cost | Three-state classification across 17 code points (section 4), a second admin knob, one migration seeding a role, bot unusable in group chats by default (`dm_only`) | Nothing now; one shared cap; no built-in group refusal |
| Parts that still apply | all | link codes (section 8), key-change handling (section 9), `conversation_kind` (the group signal; the `dm_only` refusal itself needs A) — see section 16 |

**Recommendation: A.** It is the smallest change that expresses the truth ("the adapter IS the endpoint") and it removes the one real operational wart of B (IRC and Signal cannot be sized separately). Merging it changes no behaviour (no instance is attested until an operator moves a type). Moving a type from `none` to `adapter_attested` is an explicit step that can NARROW an instance that relied on a widened `unverified-ceiling`, because the new cap starts empty; nothing ever widens without the operator widening `attested-ceiling`.

**Downsides of A, stated plainly.**
1. A second admin knob (`attested-ceiling`) that an operator must understand and size; widening it is a security decision of the same weight as widening `unverified-ceiling`.
2. The adapter becomes the verifier of sender identity. A compromised or malicious adapter can claim any LINKED native identity and acts with that principal's grants within `attested-ceiling`. The cap, not the link, is the security boundary. A is no worse than `none` here (the same adapter can do the same under `none`); it just makes the trust visible and separately capped.
3. **Group chats:** under `dm_only` (the default for attested instances) the bot gives no tools and no replies in groups (`group_tools_disabled`); a user-visible trade-off B does not impose. Group use is a conscious opt-in (`members`, optional, implemented 2026-11-15, see `docs/superpowers/specs/2026-11-15-group-policy-members-design.md`)
4. Verification is a property of the channel TYPE (`channel_manifest.verification`, joined through `channel_instance.type`; `crates/store/src/lib.rs:130`), so every instance of a type shares it; an operator who wants one Signal instance attested and another `none` must use two types.

**Choosing B** costs nothing now and loses nothing later: A can be added when a third party actually needs it, because every part of it is additive. B's only price is the shared ceiling.

## 2. Goal and non-goals

**Goal.** Define, precisely enough to implement mechanically, the interfaces a third-party device-bound adapter (scenario 1: Signal) needs in order to be used safely by KubeClaw: how its identity assertion is classified, how a user links a device identity without an operator, how a key change is surfaced, how groups are handled, and what the coordinator can and cannot verify. The user's aim: *"Kubeclaw needs to have the interfaces designed so that these third party systems can safely be used by channels and other capabilities"*; the standing frame is foundations, not features.

**Non-goals.**
- **No Signal adapter in the product.** Adapters are third party (`reference-adapters-are-vehicles`). The only code shipped for testing is a reference device-bound vehicle that exercises the core interfaces (section 14).
- **No per-identity attestation tiers in policy** (candidate design D, rejected): the largest change to the `authorize()` chokepoint, and it produces mixed caps within one conversation.
- **No device-level identities.** A user's devices fold into the account identifier the adapter sends as `native_identity` (Signal's ACI); the wire carries no device id and the identity table has no device column.
- No built-in RAG, scanners or content checks; no cryptographic verification of Signal envelopes by the coordinator (it cannot, and doing so would require session keys that defeat end-to-end encryption).
- No change to any existing scheme's behaviour.

## 3. Threat model

**What the coordinator can verify for a device-bound sender: nothing about the sender.** It can verify (a) the adapter's per-instance channel credential (`x-kubeclaw-channel-credential`, adapter guide line 43) and (b) its own policy. The sender identity, the group membership, the key fingerprint and the conversation kind are all adapter assertions.

**What the coordinator CAN do:** resolve the asserted identity only through an exact `identity` row (`resolve_principal`, `crates/store/src/lib.rs:43`), cap the result, pin a fingerprint, rate-limit and audit.

| Threat | Handling | Residual |
|---|---|---|
| **Adapter compromise** (stolen channel credential, malicious adapter) | The adapter can submit any `native_identity` and acts as the principal LINKED to it, within `attested-ceiling` intersected with the instance ceiling. Unlinked identities stay anonymous. The cap is the boundary. | Impersonation of every linked identity on that instance, within the cap. Risk 233. Credential rotation ends sessions (`session_revoked`) but links persist. |
| **Replay** | No coordinator-verifiable artefact exists. The adapter's idempotency key remains the dedupe key; the guide requires the transport's message id (Signal: timestamp + sender ACI). | Replay can only be adapter-originated; the coordinator cannot detect it. Risk 243. |
| **Number recycling / SIM swap / re-registration** | Subject is a stable account id, never a phone number (section 13). Fingerprint pinning plus `IdentityEvent` mark the link `needs_relink` (section 9). | Honest-adapter protection only; a compromised adapter simply omits the signal. TOFU window for legacy rows (risk 234). |
| **Group spoofing** (a member's message attributed to another sender; a privileged member's tool output shown to a whole group) | `dm_only` default: GROUP turns are refused (section 10). | A lying adapter can label a group DIRECT (same boundary as impersonation, risk 236). |
| **Lying `conversation_kind`** | Treated as an adapter assertion; `UNSPECIFIED` and unknown values are GROUP (fail closed). | A compromised adapter can claim DIRECT. |
| **Link-code phishing** | Code is bound to a DECLARED target native identity and redeemable only by that identity in a DIRECT conversation (section 8). | A user can be talked into declaring someone else's id; risk 239; the converse (an attacker with `identity:link` declares the victim's id) is blocked by the on-device consent step and by `identity:link` being held by nobody by default (risk 246). |
| **Operator mislabel** (marking an IRC-like adapter `adapter_attested`) | Explicit audited manifest PUT with a U5-style warning (section 11). The operator, not the adapter, chooses the scheme; an adapter can never upgrade itself. | Operator error. |

**An adapter cannot claim a stronger scheme.** The coordinator verifies `oidc_jwt`, `matrix_event` and `signed_webhook` against third parties, so a false claim fails verification. `adapter_attested` is the one value whose strength is entirely the operator's judgement of the adapter.

## 4. The three-state trust classification and every consumer

Today the classification is a boolean. `is_unverified(Option<&str>)` at `crates/policy/src/sql.rs:152` is `!matches!(v, Some("oidc_jwt") | Some("matrix_event") | Some("signed_webhook"))`, so any other string (including `None`, typos, a future value) is unverified: fail closed.

**New classification** (in `kubeclaw_policy`, replacing `is_unverified`, which is re-exported at `crates/policy/src/lib.rs:14`):

```rust
pub enum ChannelTrust { Verified, Attested, Unverified }
pub fn channel_trust(verification: Option<&str>) -> ChannelTrust {
    match verification {
        Some("oidc_jwt" | "matrix_event" | "signed_webhook") => ChannelTrust::Verified,
        Some("adapter_attested") => ChannelTrust::Attested,
        _ => ChannelTrust::Unverified,        // none, missing, unknown: fail closed
    }
}
```

Rules: unknown strings classify as `Unverified`, **never** `Attested`; `is_unverified` is **removed, not kept as a compatibility shim**, because a retained boolean would silently read `Attested` as "not unverified", i.e. verified. Every call site then fails to compile and must choose a mapping. Nothing reads `Attested` as verified.

**Consumers and the exact mapping** (every location verified against `v2` @ `7259b2a7`):

| # | Consumer | Location | Mapping |
|---|---|---|---|
| 1 | `authorize()` cap | `crates/policy/src/sql.rs:357` (`if is_unverified(...) && !exempt`), const `UNVERIFIED_CEILING_ROLE` `:16`, `load_unverified_ceiling` `:214`, channel verification lookup `:194` | `Verified` ⇒ raw ceiling, no cap. `Unverified` ⇒ ceiling ∩ perms(`unverified-ceiling`). `Attested` ⇒ ceiling ∩ perms(`attested-ceiling`). Generalise the loader to `load_ceiling_role(name)`; a missing or empty role yields an empty set (fail closed, as today). `capped_from` carries the pre-cap ceiling AND the role name. |
| 2 | U6 deny text | `crates/policy/src/sql.rs:385` ("channel is unverified; unverified-ceiling does not permit {:?} on {resource}") | Attested: `"channel is adapter-attested; attested-ceiling does not permit {:?} on {resource}"`. Both contain their role name, so the existing `reason.contains("unverified-ceiling")` assertions (`crates/policy/tests/ceiling.rs:396,410,752`) stay valid. |
| 3 | Schedule-self exemption | `crates/policy/src/sql.rs:96` (`is_schedule_self_resource`), applied at `:357` | Applies identically to `Attested`: a literal `schedule:<uuid>` with an exact raw-ceiling grant is exempt from either cap, for the same reason (a fire-time re-check is not a bindable capability). |
| 4 | Principal claims | `crates/coordinator/src/principal_claims.rs:181` (`!is_unverified(Some(v.as_db_str()))`), flag param `:54`, D4 suppression `:57` | `channel_verified = Some(true)` only for `Verified`; `Some(false)` for `Attested` and `Unverified` (so D4 suppression of username/email/groups applies to attested channels: `disclosed = channel_verified != Some(false)`). A new claim `channel_trust: "verified" \| "attested" \| "unverified"` is attached alongside, in service mode absent. |
| 5 | Broker identity token | `crates/broker/src/token.rs`: `PrincipalClaims.channel_verified` `:91`, `names()` `:103`, wire struct `:144`, `IdentityClaims` `:171`, copies at `:430` and `:674` | Add `channel_trust: Option<String>` with `#[serde(default, skip_serializing_if = "Option::is_none")]` to all of them and `"channel_trust"` to `names()` (fixed log order, after `channel_verified`). Additive: older verifiers ignore it. |
| 6 | Delegation callee identity | `crates/coordinator/src/gateway/mcp.rs:285` (`callee_identity`) | No code change beyond #4: it calls `mint_workload_identity`, which re-reads the channel verification on every mint (D9, never cached). |
| 7 | Binding-route U5 warnings | `crates/coordinator/src/admin/binding_routes.rs:35` (import), `:68` (`UNVERIFIED_CEILING_ROLE`), `:116` (`if !is_unverified(..) { return Ok(vec![]) }`), `:122` (loads the role), response struct `:73` | Rename `unverified_cap_warnings` to `ceiling_cap_warnings`: `Verified` ⇒ no warnings; `Unverified` ⇒ compare against `unverified-ceiling`; `Attested` ⇒ compare against `attested-ceiling` (warn on broad binds too). The response gains an optional `ceiling` field (`"unverified-ceiling"`/`"attested-ceiling"`, omitted when there are no warnings). |
| 8 | CLI warning text | `crates/coordinator/src/bin/kubeclaw-admin.rs:1524` | Prints `"warning: channel is {unverified\|adapter-attested}; {ceiling} does not permit {w}"` from the response's `ceiling`; falls back to the existing text when the field is absent (older coordinator). |
| 9 | Protected-role predicate | `crates/store/src/rbac.rs:410` (`is_bind_or_delete_protected_role_name`) | Add `\|\| name == "attested-ceiling"`. Without this U4 (bind and delete refused) is silently not applied to the new role. Like `unverified-ceiling` it is NOT added to `is_protected_role_name` (`:394`): the operator must still PUT it to widen it. Plus the seeding migration (section 7, analogue of 0023). |
| 10 | `verify_inbound` | `crates/coordinator/src/channel/mod.rs:398` (arms `:406` None, `:442` OidcJwt, `:461` MatrixEvent, `:546` SignedWebhook) | New `AdapterAttested` arm **reuses the `None` arm**: a presented `signed_payload` is rejected outright ("never guess a scheme", `:408-418`); otherwise `resolve_principal` on `channel:<instance>`; unlinked ⇒ `ANONYMOUS_PRINCIPAL`. The fingerprint check (section 9) is a shared helper called from this arm and from the `None` arm. Receives the `Inbound`, so `conversation_kind` is available here. |
| 11 | `cancel_covered` | `crates/coordinator/src/channel/mod.rs:602` (exhaustive match; `:606` None ⇒ true) | `AdapterAttested ⇒ true`: no signed artefact exists to capture and replay, the same reasoning as `None`. A compromised adapter can already inject a cancel for any linked user. The exhaustive match forces this decision at compile time. |
| 12 | `dedupe_key` | `crates/coordinator/src/channel/mod.rs:1248` (arm `:1257` None \| OidcJwt) | `AdapterAttested` joins that arm: the adapter's `idempotency_key`. |
| 13 | `Verification` enum | `crates/store/src/lib.rs:70`, `from_db_str` `:99`, `as_db_str` `:109` | New variant `AdapterAttested` ⇔ `"adapter_attested"`; unknown strings still `Err` (fail closed). |
| 14 | DB CHECK | `crates/store/migrations/0014_channel_verification.sql:20`, widened by `0024_signed_webhook_verification.sql` | Migration 0033 drops and re-adds `channel_manifest_verification_check` with `'adapter_attested'`. The `verification_config` CHECK (`(verification = 'signed_webhook') = (verification_config IS NOT NULL)`) is unaffected. |
| 15 | Manifest schema | `crates/proto/schemas/manifest-channel.schema.json:11` (`"verification": { "enum": [...] }`); schema tests `crates/proto/tests/schemas.rs` | Add `"adapter_attested"`. No `verification_config` for it (the `else` branch at `:85-87` already forbids it). |
| 16 | Manifest PUT / posture diff | `crates/store/src/registry.rs:785-830`, `crates/coordinator/src/admin/validation.rs:329-352`, `crates/coordinator/src/admin/registry_routes.rs:723-750` | A change to or from `adapter_attested` is a posture change: it is logged by the existing diff and, new, written to `authz_audit` with a warning (section 11). |
| 17 | e2e / test fixtures | `crates/test-support/src/fixtures.rs:113` (`widen_unverified_ceiling`), `crates/coordinator/src/bin/kubeclaw-coordinator.rs:1484-1630` (seed fixture widening the global role), `e2e/tests/unverified_ceiling.rs`, `crates/coordinator/tests/principal_claims.rs:553` (drift guard) | Add `widen_attested_ceiling`, seed-fixture support for an attested instance, and extend the drift guard (section 14). |

Two existing tests are the specification of "the classification and `authorize` agree": `channel_verified_agrees_with_authorize_for_every_verification_method` (`crates/coordinator/tests/principal_claims.rs:553`) and the `is_unverified` unit tests (`crates/policy/src/sql.rs:451-470`). Both are extended, not replaced.

## 5. The attested-ceiling role

`attested-ceiling` has the U3-U7 treatment of `unverified-ceiling`, copied one for one:

- **U3 seeded empty.** Migration 0033: `INSERT INTO role (name) VALUES ('attested-ceiling') ON CONFLICT (name) DO NOTHING` (the analogue of `crates/store/migrations/0023_unverified_ceiling_role.sql`). No `role_permission` rows. An attested channel therefore starts exactly as restricted as `none`: tools invisible, only conversation.
- **U4 protected.** Bind refused and DELETE refused for every subject kind via `is_bind_or_delete_protected_role_name` (consumer 9). PUT is allowed (that is how the operator widens it).
- **U5 warnings** at bind time on a `channel_instance` of an attested type (consumer 7).
- **U6 distinct deny reason** (consumer 2) so `audit authz` tells "the channel's own ceiling never granted this" from "the attested cap removed it".
- **U7 no admin bypass.** The `admin` role gets no special treatment in the cap computation; `authorize()` has none for `unverified-ceiling` either.
- **U9 schedule-self exemption** applies identically (consumer 3).

**Composition.** `effective = principal grants ∩ instance ceiling ∩ perms(attested-ceiling)` for an attested channel. The per-instance channel grants (`role_binding` of kind `channel_instance`) are the instance ceiling and only ever **narrow** further; they never substitute for the cap. This is the invariant review 1 forced: an assertion-only identity never exceeds a protected role. (Without the separate role, an attested channel would sit on the "verified" path, bounded only by whatever the operator bound to the instance, bypassing U3/U4/U7: rejected.)

**Per-install, not per-instance or per-type.** One `attested-ceiling` for the whole install, like `unverified-ceiling` (R2 of that spec). Two attested adapters of different risk share it (risk 240).

**Tests that must exist** are listed in section 14 (T-A through T-E); they mirror `crates/policy/tests/ceiling.rs:341,519,715`, `crates/store/tests/rbac_roles.rs:117`, `crates/store/tests/rbac_bindings.rs:360`, `crates/coordinator/tests/admin_bindings.rs:1637`, `crates/coordinator/tests/admin_roles.rs:334` and `crates/store/tests/migrations.rs:1631`.

## 6. Proto additions

File: `crates/proto/proto/kubeclaw/channel/v1/channel.proto`. All additions are additive proto3 (wire-compatible; an old coordinator ignores unknown fields, an old adapter sends zero values). Field numbers checked against the current file: `Inbound` uses 1-10 (`control = 10` is the last, `:67-77`); `ChannelMsg.payload` oneof uses 1-4 (`register`, `inbound`, `ack`, `error`, `:90-97`); the file has no `reserved` statements.

```proto
// Whether the conversation is one-to-one. Adapter-asserted.
enum ConversationKind {
  CONVERSATION_KIND_UNSPECIFIED = 0;  // treated as GROUP (fail closed)
  CONVERSATION_KIND_DIRECT = 1;
  CONVERSATION_KIND_GROUP = 2;
}

message Inbound {
  ...existing 1-10 unchanged...
  ConversationKind conversation_kind = 11;
  // The sender's current transport key fingerprint (e.g. a Signal safety-number digest).
  // Adapter-asserted. Empty = "not asserting one for this message".
  string attested_fingerprint = 12;
}

enum IdentityEventKind {
  IDENTITY_EVENT_KIND_UNSPECIFIED = 0;  // refused
  IDENTITY_EVENT_KIND_KEY_CHANGED = 1;
  IDENTITY_EVENT_KIND_DEVICE_ADDED = 2;
  IDENTITY_EVENT_KIND_DEVICE_REMOVED = 3;
}

// A transport-level identity event for a sender. NOT a message: it never creates a turn.
message IdentityEvent {
  string native_identity = 1;   // un-namespaced, same rule as Inbound.native_identity
  IdentityEventKind kind = 2;
  string fingerprint = 3;       // the NEW fingerprint, when the kind has one
}

message ChannelMsg {
  oneof payload {
    ...existing 1-4 unchanged...
    IdentityEvent identity_event = 5;
  }
}
```

**Rules.**
- `conversation_kind`: a raw value that is not 0, 1 or 2 (prost keeps unknown enum numbers as `i32`) is treated as `UNSPECIFIED`, hence GROUP. `UNSPECIFIED` is GROUP. The field is read in two places: link-code redemption on **every** weak scheme (`none` and `adapter_attested`; section 8), and the `dm_only` group gate on `adapter_attested` only (section 10). On strong schemes it is ignored. Consequence, fail closed and documented: an adapter that never sends `conversation_kind` (for example an un-upgraded IRC adapter) cannot redeem link codes; the guide says "upgrade the adapter to support linking".
- `attested_fingerprint`: read only on weak schemes (`none`, `adapter_attested`). On strong schemes it is ignored. Bounded length (e.g. 256 bytes); an over-long value is a refused turn (`turn_setup_failed`) rather than truncated.
- `IdentityEvent`: the receive loop (`crates/coordinator/src/channel/mod.rs:353`, which today handles only `ChannelPayload::Inbound` and discards the rest) gains an `IdentityEvent` arm. The instance is the SESSION's instance (`Origin.instance_id`), never a payload field. An unknown or `UNSPECIFIED` kind is **refused**: no state change, a warn log (rate-limited like `unsupported_control`, `mod.rs:617`) and an audit row with verdict `deny` and reason `unknown_kind`. The coordinator cannot answer the adapter (the stream carries only outbound turn messages back), so "refused" means "not applied and recorded". Rationale: guessing the semantics of an unknown event is worse than not applying it, and the next `Inbound`'s `attested_fingerprint` comparison still catches a real key change. Events on a strong-scheme instance are refused (`scheme_not_supported`) for the same reason ground truth lives elsewhere.
- Old coordinator + new adapter: the oneof arm is unknown, `payload` decodes to `None` and is ignored (the existing arm structure). New coordinator + old adapter: `conversation_kind = 0` ⇒ GROUP ⇒ an `adapter_attested` instance would refuse everything under `dm_only`, so an adapter MUST be upgraded before its type is moved to `adapter_attested` (documented in the guide, section 13).

## 7. Identity-table additions (migration sketch)

Next migration number is **0033** (0032 is `0032_capability_health.sql`). One migration, three parts.

```sql
-- (a) the scheme and the cap role
ALTER TABLE channel_manifest DROP CONSTRAINT channel_manifest_verification_check;
ALTER TABLE channel_manifest ADD CONSTRAINT channel_manifest_verification_check
    CHECK (verification IN ('none','oidc_jwt','matrix_event','signed_webhook','adapter_attested'));
INSERT INTO role (name) VALUES ('attested-ceiling') ON CONFLICT (name) DO NOTHING;

-- (b) identity binding state (no `linked_via` column: it would have no consumer)
ALTER TABLE identity ADD COLUMN fingerprint  TEXT;                       -- NULL = never pinned (legacy rows)
ALTER TABLE identity ADD COLUMN needs_relink BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE identity ADD CONSTRAINT identity_needs_relink_channel_only
    CHECK (NOT needs_relink OR provider LIKE 'channel:%');

-- (c) link codes
CREATE TABLE link_code (
    id                     UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    instance_id            TEXT NOT NULL REFERENCES channel_instance(id) ON DELETE CASCADE,
    target_native_identity TEXT NOT NULL,
    requester_user_id      UUID NOT NULL REFERENCES "user"(id) ON DELETE CASCADE,
    requested_via          TEXT NOT NULL,            -- the strong-scheme instance the request came from
    code_hash              BYTEA NOT NULL,           -- sha256(instance_id || 0x00 || target || 0x00 || code)
    attempts               SMALLINT NOT NULL DEFAULT 0,
    matched_at             TIMESTAMPTZ,              -- step 1 of redemption (device consent pending)
    pending_conversation_ref TEXT,
    created_at             TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at             TIMESTAMPTZ NOT NULL,
    used_at                TIMESTAMPTZ
);
CREATE UNIQUE INDEX link_code_live_hash_idx ON link_code (instance_id, code_hash) WHERE used_at IS NULL;
CREATE INDEX link_code_requester_idx ON link_code (requester_user_id, created_at);
```

Existing rows get `fingerprint = NULL` (trust on first use, section 9), `needs_relink = false`. `resolve_principal` (`crates/store/src/lib.rs:43`) gains `AND NOT i.needs_relink` for **principal resolution for turns** (the `None`/`AdapterAttested`/`MatrixEvent`/`SignedWebhook` arms of `verify_inbound`, `channel/mod.rs:419,523`, `crates/coordinator/src/auth/signed_webhook.rs:523`) and the OIDC path (`identity.rs:147,258`, where it is inert: an OIDC row is never `needs_relink`). **Admin paths do not use the filtered function:** `unlink_identity_route` (`crates/coordinator/src/admin/mod.rs:719`) resolves the target user for the A10 escalation guard, and with the filter a `needs_relink` row would resolve to nothing and the guard would be silently skipped, letting an actor who does not dominate that user unlink them. A separate raw-row store function (user id, fingerprint, `needs_relink`, includes `needs_relink` rows) serves the admin routes, the refresh and the pinning logic; a test asserts the guard still applies to a `needs_relink` row.

`group_policy` needed **no** column while `members` was deferred (implemented 2026-11-15, see `docs/superpowers/specs/2026-11-15-group-policy-members-design.md`): `dm_only` is a constant of the attested scheme. Since `group_policy: members` is now built (optional, section 10) it is `channel_instance.group_policy TEXT NOT NULL DEFAULT 'dm_only' CHECK (group_policy IN ('dm_only','members'))` plus a property in `crates/proto/schemas/manifest-channel-instance.schema.json` (which is `additionalProperties: false`).

**Declared additions beyond the decision log** (small, defensible, listed so they are reviewed rather than discovered): the `identity_needs_relink_channel_only` CHECK; the 256-byte fingerprint length cap (over-long is refused `turn_setup_failed`); `IdentityEvent` refused on strong schemes (`scheme_not_supported`); the link-code pruner and the 5-issuances-per-hour limit; the two-step device consent and its two `link_code` columns; the `IdentityEvent` rate limit and the `identity list`/`clear-relink` admin operations.

The link-code table is swept by a small pruner modelled on `run_inbound_pruner` (`crates/coordinator/src/channel/mod.rs:1325`): rows whose `expires_at` or `used_at` is older than 24 h are deleted (kept that long so the per-requester issuance rate limit can count them).

## 8. Link codes (user-initiated device linking)

**Purpose.** Today linking is operator-only (`kubeclaw-admin link-identity`, `crates/coordinator/src/admin/mod.rs:312` route, `link_identity_route` `:615`, `crates/store/src/identity.rs:403`, create-only). A phone user cannot prove control of an existing strongly-verified principal and bind their device id to it. Link codes close that. They apply to every weak-scheme instance (`none` and `adapter_attested`), so IRC benefits too.

**Request surface.** A built-in tool `kubeclaw/link_device`, implemented as a `BuiltinTool` (`crates/coordinator/src/turn/tools.rs:59`) and registered in the builtin list (`crates/coordinator/src/bin/kubeclaw-coordinator.rs:505`) next to the schedule and task tools. Arguments: `channel_instance` (the target weak-scheme instance) and `native_identity` (the DECLARED target identity: the user's own account id on that transport). `principal`, the calling channel and conversation come only from the pinned `TurnContext` (`crates/coordinator/src/turn/mod.rs:46`), never from arguments, exactly like the G2/G5b builtins. The tool:

1. refuses unless the calling channel's verification is `oidc_jwt`, `matrix_event` or `signed_webhook` (checked in the tool body via `channel_verification`; on a weak channel it is also invisible because `tool:kubeclaw/link_device` is capped by the empty ceilings);
2. is itself gated by the ordinary `tool:kubeclaw/link_device` grant through `authorize_tool` (`turn/tools.rs:111`) and by `invoke identity:link` through `authorize()` with the calling channel, so the requesting channel's ceiling applies (the authority to link is bounded by the channel it is requested from). **Nobody holds `identity:link` by default**, not even `admin` (its `admin:*` grants authority to grant, not to invoke) — an operator grants it to a role;
3. requires the target instance to exist and to be weak-scheme, and the target native identity to be non-empty, at most 256 characters, free of control characters;
4. refuses with one generic message if the identity is already linked, except the refresh case below, so the tool is not an oracle for who is linked.

**Escalation guard.** The route has no "link to user X" parameter: the code always names the REQUESTER. The admin guard (`escalation::not_dominated`, `crates/coordinator/src/admin/escalation.rs`, called at `admin/mod.rs:645`) asks whether the actor dominates the target user's grants; for a self-link it is trivially satisfied (a principal dominates itself). It adds no protection here and the study does not pretend it does. The protection is the grant `identity:link`, the declared-identity binding, and the cap.

**The code.** 12 characters of Crockford base32 (60 bits) from the OS CSPRNG, shown as `LINK-XXXX-XXXX-XXXX`. The coordinator stores only `sha256(instance_id ‖ 0x00 ‖ target ‖ 0x00 ‖ code)` in `link_code.code_hash`, never the code. TTL 10 minutes. Single use. At most 5 attempts per code. At most **3 live codes** per requester and at most 5 issuances per requester per hour (counted over the retained rows, one transaction with a row lock on the requester). The code is shown only in the tool result; it appears in no log, no audit row and no error message.

**Redemption (two steps, consent on the device).** A message on the target instance whose trimmed text matches the code shape (exactly `LINK-XXXX-XXXX-XXXX`, case-insensitive; the prefix and both hyphens are mandatory and nothing else may be in the message) is a possible redemption. The text is intercepted by SHAPE so it never reaches the model; but a reply is sent **only when the code's hash matches a live code declared for this sender** (no oracle: a shape-matching message that matches nothing gets no reply at all and consumes nothing).

- Interception point: `prepare` (`crates/coordinator/src/channel/mod.rs:627`), after `verify_inbound` (so a `signed_payload` on a weak channel is still rejected) and **before** the `dm_only` group gate and before an `Accepted` is built. It returns a new `Admit::LinkCode { .. }` variant (a sibling of `Admit::Cancel`, `:575-579`) carrying only the extracted code, the sender's `native_identity`, the `attested_fingerprint`, the conversation ref and kind. The text is never copied into an `Accepted`, never reaches the transcript, history, hooks or the LLM. A message whose text is exactly an affirmation (`YES`) is intercepted only while a pending confirmation exists for that `(instance, native_identity, conversation_ref)`; otherwise it is ordinary text.
- Side effects run in the **sequenced** section of `handle_inbound` (after `slot.wait_turn()`, `:865`), after `record_seen` on the message's idempotency key (a duplicate gets the usual `duplicate_delivery` End). Adapters with no idempotency key (`dedupe_key = None`, typical for `none`/IRC) rely on the idempotency below.
- **Step 1, match.** Atomic, one statement:

```sql
UPDATE link_code SET matched_at = now(), pending_conversation_ref = $4
 WHERE instance_id = $1 AND target_native_identity = $2 AND code_hash = $3
   AND used_at IS NULL AND matched_at IS NULL AND expires_at > now() AND attempts < 5
RETURNING requester_user_id;
```

  `$2` is the sender's asserted `native_identity`, `$3` the hash of the presented code. Order at step 1: the DIRECT check runs FIRST (non-DIRECT burns, below), then the already-linked / non-refreshable check (refused and burned, no prompt, so the device is never asked to confirm a link that would be refused), and only then the UPDATE above. One row and `conversation_kind = DIRECT`: reply (plain text, not echoing the code): "This will link this device to account <username>. Reply YES within 2 minutes to confirm." The username is shown so the owner of the device can refuse a link to an account they do not recognise (the code-phishing direction, risk 239). Nothing is linked yet.
- **DM-only on every scheme.** `conversation_kind` must be `DIRECT`. GROUP, `UNSPECIFIED` or unknown: a code whose hash matches (the sender is the declared target) is **burned** (`used_at` set) and the reply is the coded End `link_code_burned` (generic text). If nothing matched there is no reply. A sender who is not the declared target can match nothing, because the hash binds the target; their message is silently ignored (documented limit: a code posted by someone else is not burned, but it is useless to them).
- **Failed attempts count only against a matched code.** A shape-matching message that matches no code increments nothing, so junk messages cannot exhaust anyone's codes. `attempts` is incremented only when a code matched but a later condition failed (wrong conversation, not YES, requester check failed).
- **Step 2, confirm.** A message that is exactly `YES` (trim, case-insensitive) from the same `native_identity` in the same DIRECT `conversation_ref`, within 2 minutes of `matched_at`, completes the link in ONE transaction: `UPDATE link_code SET used_at = now() WHERE ... matched_at IS NOT NULL AND used_at IS NULL AND matched_at > now() - interval '2 minutes' AND pending_conversation_ref = $4 RETURNING requester_user_id`, then the identity write below. Anything else from that identity while a confirmation is pending (another message, `NO`, timeout) leaves it pending until it lapses; a later fresh code match is not possible for a matched code (the code is spent for retry purposes: request a new one).
- **Idempotent under redelivery.** Keyed by the consumed code: a redelivery of the code message finds `matched_at` already set and produces no new reply; a redelivery of the `YES` finds `used_at` set and, because no pending confirmation remains, is ordinary text (the idempotency key dedupe applies first where the adapter sends one). No spurious `link_code_refused` follows a success. Without an adapter idempotency key (IRC) a redelivered `YES` becomes an ordinary turn from the now-linked principal: harmless, and the guarantee about no second reply covers the code message only.
- **Create-only, with one exception** (clarification (c)). If an `identity` row exists for `(channel:<instance>, native_identity)`: refused, code burned, **unless** the row is `needs_relink` AND owned by the requesting `user_id`, in which case redemption **refreshes** it: `UPDATE identity SET needs_relink = false, fingerprint = $fp WHERE provider = $p AND subject = $s AND user_id = $requester AND needs_relink`. Otherwise the row is created with `fingerprint = $fp` pinned from the confirming Inbound's `attested_fingerprint` (NULL if the adapter sent none; section 9).
- **Re-check the requester** at both steps: the requester must still be an active human user and still hold `invoke identity:link`: `authorize()` with `channel: None` (the attested channel is deliberately NOT used: its `attested-ceiling` is empty by default and would always deny; the channel ceiling was applied at request time against the channel the request came from). A disabled requester cannot have a code redeemed.
- **Replies.** Step 1 (matched, DIRECT): the confirmation prompt above. Success: a plain-text End ("This account is now linked."). A matched-but-failed redemption: coded End `link_code_refused` with one fixed message. Burned in a group: `link_code_burned`. Nothing matched: no reply.
- **Audit** (section 12).

**What this does and does not prove.** It binds a code to a declared device identity and prevents phishing a code to a different native id: a code requested for identity X redeems only when X sends it, so an attacker who obtains or is sent the code cannot use it from another account. It does **not** prove the sender is X: on a weak scheme "sent by X" is an adapter assertion. A compromised adapter can still redeem as X (and, more simply, impersonate any already-linked identity). The cap, not the link, is the security boundary.

**Social engineering, both directions.** (1) An attacker cannot make a victim link the attacker's device: the code binds the victim's declared id. (2) The harder direction: an attacker holding `identity:link` on a strong-scheme account requests a code DECLARING THE VICTIM'S native id and talks the victim into sending the string to the bot; the victim's device would then be linked to the ATTACKER's principal. Mitigations: `identity:link` is held by nobody by default (operator grant), and the two-step consent on the device names the account the device would be linked to and requires an explicit `YES`; a victim who does not recognise the account says nothing and the code lapses. Residual: a victim who confirms anyway (risk 239). (3) The request tool echoes the declared identity back so the requester sees what they are linking.

**Weak identifiers.** On nick-based transports (IRC) the declared native identity is a changeable, spoofable nick: the bind is weaker (a nick takeover inside the 10-minute window redeems), which is why the guide requires a stable account id and why IRC's account tag (SASL) is preferred over a nick (risk 244).

**User experience gap.** A Signal user must know their own ACI to declare it. Obtaining it is adapter-local (an adapter command such as "whoami"), not a product feature; a typo fails safely (nothing redeems).

## 9. Key-change flow

**Goal.** Stop a recycled number, SIM swap or re-registration from silently inheriting a previous owner's principal. **Scope, stated plainly:** this protects against honest-adapter events (number recycling, a safety-number change the adapter observes). It does NOT protect against a compromised adapter, which omits the signal or sends the old fingerprint.

**Pinning points** (clarification (e)):
1. **At link-code redemption**: the redeeming Inbound's `attested_fingerprint` is stored in `identity.fingerprint` (never NULL for a code-created link if the adapter sent one).
2. **Via the operator**: `link-identity` gains an optional `--fingerprint` (`LinkIdentityArgs`, `crates/coordinator/src/bin/kubeclaw-admin.rs:128`; the request body of `link_identity_route`, `admin/mod.rs:615`; `identity::link_identity`, `identity.rs:403`).
3. **Trust on first use, only for legacy NULL rows**: a linked row with `fingerprint IS NULL` pins the first non-empty `attested_fingerprint` it sees, with an audit row (`tofu_pinned`). This is a documented window: if the number was already recycled before first contact, the attacker's key is pinned (risk 234). Operator-linked rows should use `--fingerprint`.
4. **An adapter that never sends fingerprints** gets no key-change protection at all (documented; the guide requires attested adapters to send one on every Inbound, and conformance warns).

**Per-message comparison** (a shared helper in the `None` and `AdapterAttested` arms of `verify_inbound`, `mod.rs:406`): after `resolve_principal` finds a linked row, if the Inbound carries a non-empty `attested_fingerprint`, one atomic statement decides:

```sql
WITH old AS (
    SELECT provider, subject, fingerprint AS old_fp, needs_relink AS old_nr
      FROM identity WHERE provider = $1 AND subject = $2 FOR UPDATE
)
UPDATE identity i
   SET fingerprint  = COALESCE(old.old_fp, $3),
       needs_relink = old.old_nr OR (old.old_fp IS NOT NULL AND old.old_fp <> $3)
  FROM old
 WHERE i.provider = old.provider AND i.subject = old.subject
RETURNING i.needs_relink, old.old_fp IS NULL AS pinned;
```

The `FOR UPDATE` pre-image makes concurrent first messages race harmlessly (one pins, the other compares). This write happens in the **prepare phase** (parallel, before dedupe and ordering), so a duplicate, replayed or later-refused message (quota, `dm_only`) still pins a fingerprint or marks `needs_relink`; accepted (a replay carries the same fingerprint, so it is idempotent). Outcomes: first fingerprint ⇒ pinned, audited; equal ⇒ no change; differs ⇒ `needs_relink = true`, audited, and **this** message resolves to `ANONYMOUS_PRINCIPAL`. An Inbound with an empty fingerprint skips the comparison: a message with no fingerprint from a row that HAS a pinned fingerprint is processed **unprotected** (the adapter asserted nothing to compare; logged at debug). The same statement guards `needs_relink`: `resolve_principal` already returns `None` for a `needs_relink` row (section 7), so every later message from that identity is anonymous until re-linked.

**`IdentityEvent` handling.** `KEY_CHANGED` for a linked `(channel:<instance>, native_identity)` sets `needs_relink = true` (audited); the event's `fingerprint` is NOT stored (the new key is not trusted until a re-link pins it). `DEVICE_ADDED` and `DEVICE_REMOVED` are audited only: devices fold into the account id, and the identity table has no device concept. An event for an unlinked identity is audited and changes nothing.

**Mass-relink limit and operator tools (S1).** A compromised or buggy adapter could mark every linked identity `needs_relink`, a durable denial of service that outlives the compromise. Mitigations: (1) a per-instance rate limit on `IdentityEvent` (default 30 per minute; excess events are ignored with ONE audit row per window, `identity:key`, reason `event_rate_limited`; the same limiter bounds fingerprint-mismatch flags); (2) an admin list, `kubeclaw-admin identity list --needs-relink [--instance <id>]` (new route `GET /admin/identities?needs_relink=true[&instance=]`, `admin:users`), because today no surface shows which identities are `needs_relink`; (3) an audited bulk clear, `kubeclaw-admin identity clear-relink --instance <id>` (sets `needs_relink = false` for the instance's rows, one audit row with the count; the fingerprints stay so a genuinely changed key flags again). Limiter state is per replica, in memory (the single-coordinator-replica invariant). Excess events are dropped, which also drops genuine key changes in a legitimate burst (a restore or re-sync) from an adapter that sends no fingerprints; a message whose fingerprint mismatches still resolves ANONYMOUS for that message even when the limiter declined to persist `needs_relink`. `clear-relink` also has a per-identity form (`--native-identity <id>`), and its CLI prints a warning that clearing re-trusts identities whose number may really have been recycled. Risk 245.

**Recovery.** Re-link by code (section 8, the refresh exception: the row is `needs_relink` and owned by the requester), by the operator's bulk clear (above), or by an operator `unlink-identity` then `link-identity` (create-only, optionally with `--fingerprint`; this creates a NEW row, so there is no "cleared" event for it, only unlink and link).

**Dequeue re-check (NEW work; clarification (a)).** G5a already re-checks one thing at dequeue: `auth::verified_hash_still_current` (the channel credential that admitted the message, `crates/coordinator/src/channel/mod.rs:1019`, inside the `Entered::Queued` arm `:1009-1040`). It does not re-check the principal. Ownership is fixed at acceptance (adapter guide section 10, lines 221-232). The new check, in the same `Ok(guard)` arm after the credential check and before `record_seen`:
- `Accepted` gains `weak_sender: Option<String>`, set by `verify_inbound` only when the scheme is weak and the principal resolved to a non-anonymous user.
- At dequeue, if `weak_sender` is `Some(native)`: one query for `(channel:<instance>, native)`; if the row is now `needs_relink`, drop the guard, release the slot and `end_coded(.., "identity_needs_relink", ..)` (sibling of `SESSION_REVOKED_CODE`, `mod.rs:51`). The check can only **end** a message; it never re-owns one (a mid-queue link does not re-own, unchanged). Query failure fails closed (end).
- Cost: one indexed primary-key lookup per dequeued weak-scheme message.

**What `needs_relink` does NOT revoke** (documented, risk 237): a turn already running; delegation tokens already minted for the principal (`sub` is the user); background tasks (G5b/G5c) and schedules (G2) owned by the principal, which fire as the principal through originated turns and do not consult the identity table. To cut those off the operator disables or deletes the user. `needs_relink` is a channel-resolution state, not a user-status change.

## 10. Groups

The coordinator cannot know a conversation is a group: `Inbound` carries an opaque `conversation_ref` only. `conversation_kind` (section 6) is the adapter-asserted signal, with `UNSPECIFIED` treated as GROUP.

**`dm_only` (the default; it was the only behaviour while `members` was deferred, now implemented, see section 10) for `adapter_attested` instances.** A message whose `conversation_kind` is not `DIRECT` is **refused** with the coded End `group_tools_disabled`. It is not run as the anonymous principal (clarification (d)): an anonymous turn with no channel quota bucket is refused by `quota::check_and_consume` anyway (`crates/coordinator/src/quota.rs:240`, `AnonymousDenied`), and an operator-provisioned shared channel bucket would make every anonymous sender share one budget, which is confusing. Explicit refusal is clearer and has no quota side effects.

- Enforcement point: `prepare` (`mod.rs:627`), after `verify_inbound` and the link-code interception, **before** the `Accepted` is built and before ownership, dedupe or quota. It cannot live in `authorize()`, which has only principal plus channel and no conversation context (`crates/policy/src/engine.rs` `AuthzRequest`). `conversation_kind` reaches it because `verify_inbound` and `prepare` already receive the whole `Inbound`.
- Applies to `CONTROL_CANCEL` too (a cancel in a group cannot target a turn that cannot exist).
- Consequence: by default the bot is unusable in groups on an attested instance (risk 241). Group conversations are a conscious opt-in, not a default.
- G5a interaction: ownership keys an anonymous sender by `native_identity` (`crates/coordinator/src/turn/control.rs:55-70`), so DM queue limits and cancels stay per-sender. G2: nothing in a group can create schedules or tasks, since no group turn runs.
- A lying adapter can label a group DIRECT: the same boundary as impersonation (risk 236).

**`group_policy: members` (OPTIONAL; originally deferred, now implemented).** Opt-in per instance: GROUP turns run with the per-message sender's grants (the sender is still adapter-asserted), still within `attested-ceiling`. The honest warning that comes with it: a linked member's tool output is visible to the whole group. Not built in the first implementation.

Status: `members` is now implemented; see `docs/superpowers/specs/2026-11-15-group-policy-members-design.md`.

## 11. Lifecycle and migration

- **`none` to `adapter_attested`** is an explicit, audited operator action (a `PUT` of the channel manifest changing `verification`; `crates/coordinator/src/admin/registry_routes.rs:723-786`, `validation.rs:329-352` already compute a security-posture diff and log it). New: (a) an `authz_audit` row (resource `channel-manifest:<type>`, reason `verification:none->adapter_attested`, via the admin principal); (b) a U5-style warning in the PUT response listing the bindings of the type's instances whose permissions `attested-ceiling` does not fully cover (so the operator sees what the new cap narrows or what widening they would need); (c) **never automatic**. Because `attested-ceiling` is seeded empty, the move first narrows (or leaves unchanged) the instance relative to a widened `unverified-ceiling`.
- **Existing links** keep working: `fingerprint` NULL, TOFU on first contact (section 9).
- **The adapter must be upgraded first** (for linking on any weak scheme, and for everything on attested; it must send `conversation_kind`, `attested_fingerprint`, a stable account id), otherwise `UNSPECIFIED ⇒ GROUP` refuses everything under `dm_only`.
- **Instance rename or redeploy orphans links.** The identity namespace is `channel:<instance_id>`, so a new instance id starts with no links (everyone anonymous). The instance id must be stable across redeploys. An admin `identity relink-instance --from <id> --to <id>` operation is **OPTIONAL (deferred unless needed)**: audited, create-only, refused if any target row exists. Absent it, the operator re-links or keeps the old id.
- **Two live instances on one transport account are unsupported** (double delivery; dedupe is per instance). Documented in the guide.
- Moving back to `none` is the same PUT; fingerprints and `needs_relink` are retained but only read on weak schemes, so they stay meaningful.
- A type cannot be attested for some instances and `none` for others (section 1, downside 4).

## 12. Audit events

No new audit table. Reuse `authz_audit` (`principal` nullable and not a foreign key; `verb`; `resource`; `verdict`; `reason TEXT`; `via`, migration `0025_workload_gateway.sql:41`). A new writer `insert_identity_audit(pool, principal: Option<Uuid>, resource, verdict, reason, via)` in `crates/store/src/audit.rs` is a clone of `insert_exchange_audit` (`audit.rs:112`, verb fixed `invoke` to satisfy the `verb` CHECK, `via` set by the coordinator, never request input). Resources are exact-match filterable with the existing `kubeclaw-admin audit authz --resource`.

| Event | Resource | Verdict | Reason (examples) | principal |
|---|---|---|---|---|
| Code issued | `identity:link` | allow | `code_issued;instance=<i>;target_hash=<8 hex>` | requester |
| Code refused at request | `identity:link` | deny | `request_refused;<generic>` | requester |
| Consent prompt issued | `identity:link` | allow | `consent_prompted;instance=<i>;target_hash=<8 hex>` | requester |
| Consent lapsed | `identity:link` | deny | `consent_lapsed;instance=<i>` | requester |
| Code redeemed | `identity:link` | allow | `redeemed;instance=<i>;fingerprint=pinned\|none;refresh=0\|1` | requester |
| Redemption refused | `identity:link` | deny | `redemption_refused;instance=<i>` | requester if matched, else NULL |
| Code burned | `identity:link` | deny | `burned;reason=group\|already_linked` | requester |
| `KEY_CHANGED` received | `identity:key` | allow | `key_changed;instance=<i>;linked=0\|1` | linked user or NULL |
| `needs_relink` set / cleared | `identity:key` | allow | `needs_relink_set;via=event\|fingerprint` / `needs_relink_cleared;via=code\|admin_one\|admin_bulk` (operator unlink + link creates a new row and is logged by `tracing`, not as a clear) | user |
| TOFU pin | `identity:key` | allow | `tofu_pinned;instance=<i>` | user |
| Unknown event kind | `identity:key` | deny | `unknown_kind;instance=<i>` | NULL |
| Scheme change | `channel-manifest:<type>` | allow | `verification:<old>-><new>` | admin |
| `relink-instance` (optional) | `identity:relink-instance` | allow | `from=<a>;to=<b>;moved=<n>` | admin |

`via` is `channel:<instance>` for channel-originated events. The code, its hash and the declared native identity in full never appear in any row (`target_hash` is a truncated hash so two rows can be correlated without disclosing the id). The engine's own `authorize()` rows for `tool:kubeclaw/link_device` and `identity:link` are written as for every check. Admin-initiated link and unlink continue to log through `tracing` as today (`admin/mod.rs:670`); making those `authz_audit` rows is a separate, optional improvement and not required here.

## 13. Adapter-guide requirements

New section in `docs/channel-adapter-guide.md` (extends section 8 "Verification and trust", `:195-201`, and the security checklist `:15`), written for a third-party device-bound adapter:

1. **Subject.** `native_identity` MUST be a stable account identifier (Signal: the ACI UUID), never a phone number. Numbers are reassigned. A number may be shown only as display metadata in a reply, never sent as the identity.
2. **Idempotency.** `idempotency_key` MUST be the transport's message id (Signal: timestamp plus sender ACI). The coordinator cannot detect adapter replay.
3. **Fingerprints.** Send `attested_fingerprint` on every Inbound (the sender's current identity-key fingerprint). Without it there is no key-change protection (conformance warns).
4. **`IdentityEvent`.** Send `KEY_CHANGED` the moment the transport reports a safety-number or identity-key change, `DEVICE_ADDED`/`DEVICE_REMOVED` for audit. Un-namespaced `native_identity`, as everywhere.
5. **`conversation_kind`.** Set `DIRECT` for one-to-one conversations and `GROUP` for groups. A coordinator treats anything else as GROUP; lying is a trust breach.
6. **Link codes.** Do not forward, log or store a link code; send it as a normal message from the user. It will be intercepted; do not echo it.
7. **One live instance per transport account**, and a stable instance id across redeploys.
8. **Upgrade the adapter before moving its type to `adapter_attested`.**
9. **Stating the model:** on `adapter_attested` the adapter is the cryptographic endpoint and the verifier of sender identity; KubeClaw trusts its channel credential and caps it with `attested-ceiling`.
10. Cancel is honoured on `adapter_attested` (section 10 of the guide's table gains the row).

Conformance (`conformance/channel`, `kubeclaw-conformance-channel`, guide `:203-219`) gains, all passive and optional: `native_identity_is_stable_account_id` (warn on phone-number-shaped ids), `attested_fingerprint_present` (warn when an attested adapter never sends one), `conversation_kind_set` (warn on `UNSPECIFIED`). Conformance cannot test cryptographic identity, only protocol survival (as it already states).

## 14. Implementation map (ordered tasks, files, tests)

Order and dependencies (not independently mergeable): **Task 0** is the shared migration `0033` (all three parts of section 7) plus the proto fields of section 6 and the reference vehicle, landed first so every later task's e2e has a vehicle; The Rust `Verification::AdapterAttested` variant (with `from_db_str`/`as_db_str`) and the manifest schema enum are part of Task 0, so the vehicle's attested smoke runs; Tasks 1-3 depend on Task 0's variant and migration; Tasks 5-7 depend on Task 0's columns, table and proto fields. Where a later task lists e2e it means via the Task 0 vehicle. Optional items are marked. Test levels per the standing rule: unit, integration (real Postgres, in-process coordinator), e2e (minikube cluster); where a level genuinely does not apply it is said.

**Task 0 — Shared foundation: migration 0033, proto fields, reference vehicle.** One migration (section 7, all three parts, migration test T-E), the `Verification::AdapterAttested` variant and schema enum (unit round-trip tests), the proto additions of section 6, and the vehicle `reference/channel-device` (previously Task 8; see below). Tests: migration test (role seeded empty, CHECK accepts the value, columns and `link_code` exist); proto round-trip and old-shape decoding (unit and integration, formerly Task 4); vehicle: unit tests for its request-to-`Inbound` mapping and one e2e smoke (it registers, sends a DM `Inbound` with an ACI-shaped id, fingerprint and kind, and receives the reply). Task 4's e2e remains n/a on its own.

**Task 1 — Three-state classification and `attested-ceiling` (decision-gated).**
Files: `crates/policy/src/sql.rs` (`channel_trust`, remove `is_unverified`, `load_ceiling_role`, deny text), `crates/policy/src/lib.rs:14`, `crates/store/src/rbac.rs:410` (the variant, migration `0033` and schema enum landed in Task 0), `crates/coordinator/src/admin/binding_routes.rs`, `crates/coordinator/src/bin/kubeclaw-admin.rs:1524`.
- Unit: `channel_trust` table (the five verified/attested/unverified values, unknown strings and case variants ⇒ `Unverified`); `Verification` round-trip incl. `adapter_attested`; `is_bind_or_delete_protected_role_name("attested-ceiling")`; the schema accepts/rejects the enum; deny-text strings.
- Integration: T-A freshly migrated empty `attested-ceiling` denies everything on an attested instance (mirror `crates/policy/tests/ceiling.rs:519`); T-B a widened `attested-ceiling` caps a wide instance binding with the distinct reason (mirror `:341`); T-C `unverified-ceiling` does not cap an attested channel and `attested-ceiling` does not cap a `none` channel (the two roles are independent); T-D bind and delete of `attested-ceiling` refused for every subject kind and PUT allowed (mirror `crates/store/tests/rbac_bindings.rs:360`, `crates/coordinator/tests/admin_bindings.rs:1637`, `crates/coordinator/tests/admin_roles.rs:334`); T-E migration seeds the role empty and the CHECK accepts the value (mirror `crates/store/tests/migrations.rs:1631`); U5 warnings for an attested bind (mirror `admin_bindings.rs:1685,1763`); schedule-self exemption identical on attested (mirror `ceiling.rs:649,715`).
- e2e: an attested instance (via the vehicle, task 8) cannot see a tool until `attested-ceiling` is widened, then can (mirror `e2e/tests/unverified_ceiling.rs`), and `unverified-ceiling` widening does not affect it.

**Task 2 — Claims.** Files: `crates/coordinator/src/principal_claims.rs:181`, `crates/broker/src/token.rs` (`channel_trust`), `reference/capability-echo/src/main.rs:251` (surface it), SDK doc.
- Unit: `principal_claims` with `Attested` ⇒ `channel_verified = Some(false)`, `channel_trust = "attested"`, D4 suppression applied; token round-trip with and without `channel_trust`; `names()` order.
- Integration: extend `channel_verified_agrees_with_authorize_for_every_verification_method` (`crates/coordinator/tests/principal_claims.rs:553`) with `adapter_attested` (must deny with an empty cap and report `Some(false)`); `crates/coordinator/tests/identity_claims_delivery.rs` and `gateway_pipeline.rs:3083` analogues for an attested channel.
- e2e: capability-echo reports `channel_trust: attested` for a turn through the attested instance (`e2e/tests/identity.rs:1073` pattern).

**Task 3 — Scheme plumbing in the coordinator.** Files: `crates/coordinator/src/channel/mod.rs` (`verify_inbound` arm `:406`, `cancel_covered` `:602`, `dedupe_key` `:1248`), `crates/coordinator/src/admin/validation.rs` + `registry_routes.rs` (posture warning and audit row, section 11).
- Unit: `cancel_covered(AdapterAttested)`; `dedupe_key` uses the idempotency key; a `signed_payload` on an attested channel is rejected (copy of the `None` test).
- Integration: attested instance, unlinked sender ⇒ anonymous; linked sender resolves; CANCEL honoured; duplicate delivery deduped (`crates/coordinator/tests/channel_service.rs` patterns); the manifest PUT none→attested writes the audit row and returns the warning.
- e2e: through the vehicle, a linked sender is capped, an unlinked one is anonymous, cancel works.

**Task 4 — Proto fields (folded into Task 0; kept here for its tests).** Files: `channel.proto`, generated code, `crates/proto/tests` (wire compatibility), `docs/channel-adapter-guide.md` wire table.
- Unit: prost round-trip of the new fields; an unknown `conversation_kind` number decodes and maps to GROUP; unknown `IdentityEventKind` number is surfaced as unknown.
- Integration: an old-shape `Inbound` (fields 1-10 only) decodes with `conversation_kind = 0`; a `ChannelMsg` with `identity_event` is delivered to the handler.
- e2e: n/a on its own (covered by tasks 5-7); stated explicitly.

**Task 5 — Key change.** Files: (migration landed in Task 0) identity columns, `crates/store/src/identity.rs` (pinning, `needs_relink`, refresh), `crates/store/src/lib.rs:43`, `crates/coordinator/src/channel/mod.rs` (helper, `IdentityEvent` arm `:353`, `Accepted.weak_sender`, dequeue re-check `:1009-1040`, `IDENTITY_NEEDS_RELINK_CODE`), `kubeclaw-admin.rs:128` and `admin/mod.rs:615` (`--fingerprint`).
- Unit: fingerprint state machine (NULL→pin, equal, differ, empty skip); event kind handling; unknown kind refused; `resolve_principal` returns `None` for `needs_relink`.
- Integration: TOFU pin audited; differing fingerprint ⇒ that message anonymous and later ones too; `KEY_CHANGED` event ⇒ `needs_relink`; a queued message whose owner turned `needs_relink` while waiting ends with `identity_needs_relink`, releases the slot, and a mid-queue link still does not re-own; a running turn is not interrupted; delegation token and schedule of the principal are unaffected (assert, documenting risk 237); recovery by operator unlink+link with `--fingerprint`.
- e2e: vehicle sends a message, then a key-change event, then a message ⇒ the second is anonymous (tool call refused); a queued message behind a long turn ends coded.

**Task 6 — Link codes.** Files: (migration landed in Task 0) `link_code`, `crates/store/src/link_code.rs` (new), `crates/coordinator/src/identity_link.rs` (new: request, redeem, shape matcher), `crates/coordinator/src/channel/mod.rs` (`Admit::LinkCode`, sequenced handling, `link_code_refused`/`link_code_burned`), `crates/coordinator/src/bin/kubeclaw-coordinator.rs:505` (register `kubeclaw/link_device`), pruner.
- Unit: code format and entropy; hash binds instance and target; shape matcher (accepts separators/case, rejects ordinary text); TTL/attempt/live-cap/rate-limit arithmetic; reply texts contain no code.
- Integration: request on `oidc_jwt`/`matrix_event`/`signed_webhook` succeeds only with `invoke identity:link` and `tool:kubeclaw/link_device`; refused on a weak channel; redeem by the declared identity in DIRECT creates the link; a redemption from another native id matches nothing, gets no reply and consumes no attempt; a shape-matching junk message likewise; attempts increment only on a matched-but-failed redemption and 5 of those kill that code; a matched code in GROUP/UNSPECIFIED is burned (the DIRECT check runs before the step-1 UPDATE); single use under a concurrent double match and double `YES` (exactly one wins); expiry and the 2-minute consent lapse (audited); a fourth live code refused; already-linked or non-refreshable refused and burned at step 1 before any prompt; refresh allowed only for `needs_relink` rows owned by the requester; disabled requester cannot be redeemed; the redemption text is absent from the transcript, history and hooks; duplicate delivery does not redeem twice.
- e2e: vehicle plus the web/oidc channel: request a code on the strong channel, send it from the vehicle's declared DM identity, then the vehicle sender is linked and capped; the group variant burns it. Two-step consent: a matching code yields the account-naming prompt and nothing links until `YES` from the same identity and DM within 2 minutes; `YES` without a pending confirmation is ordinary text; a shape-matching non-matching message gets no reply and consumes no attempts; redelivery of the code message and of `YES` produces no second reply; an `UNSPECIFIED` adapter cannot redeem on `none` either.

**Task 7 — Groups.** Files: `channel/mod.rs` (`prepare`: dm_only gate, `GROUP_TOOLS_DISABLED_CODE`).
- Unit: kind mapping (`UNSPECIFIED`, unknown, `GROUP` ⇒ refused; `DIRECT` ⇒ proceeds); the gate is skipped on non-attested schemes.
- Integration: a GROUP message on an attested instance ends `group_tools_disabled` before any quota or dedupe effect; DIRECT proceeds; a cancel in a group is refused; `none` instances unaffected.
- e2e: vehicle GROUP vs DIRECT.

**Task 8 — Reference device-bound test vehicle (a vehicle only; built in Task 0, specified here).** `reference/channel-device` (workspace member), modelled on `reference/channel-http`: an HTTP control surface that lets the e2e harness make the adapter send an `Inbound` with chosen `native_identity` (an ACI-shaped UUID), `attested_fingerprint`, `conversation_kind` and a message id as the idempotency key, and an `IdentityEvent`. It implements no cryptography, no transport and no Signal; it exists only to exercise the core interfaces (`reference-adapters-are-vehicles`: production adapters are third party; polish is cut). Test-support: `widen_attested_ceiling`, `insert_channel(pool, id, "adapter_attested")`, e2e seed-fixture support (`kubeclaw-coordinator.rs:1484-1630`). Tests: unit tests of the HTTP-to-`Inbound` mapping (all fields, `IdentityEvent`), and an integration test that the vehicle passes `kubeclaw-conformance-channel` including the three new optional checks.

**Task 9 — Docs.** `docs/channel-adapter-guide.md` (section 13 above), `docs/INSTALL.md` (the `attested-ceiling` knob, the manifest PUT, the link-code operator setup), `docs/PROJECT-STATE.md` (risks 233+), roadmap G7 row, conformance checks. Tests: unit tests for each new conformance check (a phone-number-shaped id warns, a missing fingerprint warns, `UNSPECIFIED` warns, a compliant adapter passes) and a passing run of the suite against the vehicle; a doc-lint that the guide mentions every new field.

**Operator tools (S1).** Part of Task 5: `identity list --needs-relink`, `identity clear-relink --instance` (routes, CLI, audit). Tests: unit (rendering, filter), integration (list shows only `needs_relink` rows of the instance; bulk clear audits the count and keeps fingerprints; the A10 guard still applies to unlinking a `needs_relink` row), `IdentityEvent` rate limit (31st event in a minute ignored with one audit row), e2e (flood events from the vehicle, list, clear).

**Optional / deferred.** Task 10: `identity relink-instance` (admin route, store function, CLI, audit). Task 11: `group_policy: members` (column, schema property, pipeline change, test that members' grants apply per sender within the cap). Task 11 is implemented; see `docs/superpowers/specs/2026-11-15-group-policy-members-design.md`.

**Mutation checks** (atomic mutate/test/restore with `touch` after restore, per `mutation-check-hygiene`): `channel_trust` returns `Verified` for `adapter_attested`; the attested branch loads the wrong role; `cancel_covered` false; the `dm_only` gate removed; `UPDATE ... used_at` made non-atomic; create-only check removed; DIRECT check removed; `needs_relink` filter removed from `resolve_principal`; dequeue re-check removed. Each must fail a named test.

## 15. Accepted risks (continue PROJECT-STATE numbering; highest today is 232, verified)

233. **A compromised adapter impersonates every LINKED identity on its instance, within `attested-ceiling`.** The adapter is the verifier; the cap is the boundary, the link is not. Same exposure as `none` today, now separately capped. Credential rotation ends sessions but links persist.
234. **Trust-on-first-use window and fingerprint-less adapters.** A legacy NULL-fingerprint link pins the first fingerprint it sees (if the number was recycled earlier, the attacker's key is pinned); an adapter that never sends fingerprints has no key-change protection. Pin at redemption and with `--fingerprint` to avoid it.
235. **Fingerprints and `IdentityEvent` are adapter-honest only.** They stop accidents (recycled number, safety-number change), not an attacker who controls the adapter.
236. **A lying `conversation_kind`.** A compromised adapter can mark a group DIRECT and so bypass `dm_only` and redeem codes in a shared audience.
237. **`needs_relink` does not revoke running turns, minted delegation tokens, background tasks or schedules** owned by the principal. Only new channel resolution and queued-message dequeue are affected. The operator disables the user to cut those off.
238. **The link code is visible to the model and the strong-channel transcript** (it travels in a tool result) and to the LLM provider. It is bound to a declared native identity, single use and 10 minutes, so a leaked code is useless from another account.
239. **Declared-identity social engineering and ACI discoverability.** A user can be talked into declaring someone else's id when requesting a code (linking that person to the user's principal; the converse direction, an attacker declaring a victim's id, is risk 246); a user may not know their own ACI.
240. **One `attested-ceiling` per install.** Two attested adapters of different risk share it (as R2 for `unverified-ceiling`).
241. **`dm_only` makes the bot unusable in groups by default** on an attested instance; opting in (`members`, optional) shows privileged output to the whole group (implemented 2026-11-15, see `docs/superpowers/specs/2026-11-15-group-policy-members-design.md`).
242. **Verification is per channel TYPE.** All instances of a type are attested or not together; a rename or redeploy with a new instance id orphans its links, and two live instances on one transport account double-deliver (documented as unsupported; `relink-instance` optional).
243. **Replay detection is the adapter's.** The coordinator dedupes on the adapter-supplied message id and cannot see adapter-originated replay; `ts` stays unchecked.
244. **Shape-based redemption interception can swallow a legitimate message, and nick-based binds are weak.** A user whose ordinary DM text matches the 60-bit code shape is intercepted (no reply unless a code matched); on IRC the declared identity is a spoofable nick, so a takeover inside the window can redeem (the confirmation step names the account but cannot prove the device).
245. **Compromised-adapter mass relink.** A compromised or buggy adapter can mark every linked identity `needs_relink` with `KEY_CHANGED` events; the flag is durable and outlives the compromise and credential rotation. Bounded by the per-instance event rate limit, visible with `identity list --needs-relink`, recoverable with the audited bulk clear.
246. **Link-code direction attack.** An attacker with `identity:link` can declare a victim's id and ask the victim to send the code; the device-side confirmation names the account but a victim who answers YES anyway is linked to the attacker's principal. Mitigated by `identity:link` being held by nobody by default.

## 16. If the user chooses "stay none"

Option B means no `adapter_attested`, no `attested-ceiling`, no three-state classification (tasks 1-3, and the scheme parts of 4 and 11, are dropped; consumers 1-17 are unchanged). Device-bound adapters register as `verification: none`, share `unverified-ceiling` with IRC (R2) and every user is anonymous until linked. What **still applies** unchanged because it operates on weak schemes generally (`none` is weak):

- **Link codes (section 8, task 6)** (they require `conversation_kind = DIRECT`, so a `none` adapter must send it or it cannot redeem): the request tool and redemption work on any `none` instance as written; only the target-scheme check names `none` alone. Removes operator toil for IRC and for any `none` adapter.
- **Key-change handling (section 9, task 5):** `attested_fingerprint` and `IdentityEvent` are read in the `None` arm; pinning, `needs_relink`, the dequeue re-check and `--fingerprint` all apply. The field names keep "attested" for wire stability; their semantics ("the adapter asserts the sender's key fingerprint") are the same on `none`.
- **`conversation_kind` (section 6, task 4):** the field is added so the adapter can state it. It is used by link-code redemption (DM-only, burn in groups). The `dm_only` turn refusal (`group_tools_disabled`, section 10) needs a scheme-level default and is therefore specified only for `adapter_attested`; under B an operator who wants it would need a per-instance setting (`group_policy`, section 7), which is the optional deferred column. Under plain B, groups on a `none` device-bound instance behave as they do today: the sender is adapter-asserted per message and unlinked senders are anonymous.
- The adapter-guide requirements 1-3, 5-7 (stable account id, message id idempotency, fingerprints, `conversation_kind`, code handling, one live instance) apply; item 9 states the model as "unverified, capped by `unverified-ceiling`".

What is lost: a separately sized cap for device-bound channels, the `channel_trust` claim distinguishing attested from unverified (capabilities see `unverified` for both), and the built-in `dm_only` default.
