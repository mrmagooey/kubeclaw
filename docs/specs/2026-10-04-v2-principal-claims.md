# KubeClaw v2 — principal claims for workloads (interface gap G1)

STATUS: APPROVED (2026-10-04) — auto-develop; independent coherence review
rejected rounds 1 and 2 and approved round 3 (six non-blocking notes, folded
in below). Base: `v2` @ `825729fa`. Roadmap:
`docs/plans/2026-10-04-v2-interface-gaps-roadmap.md` (G1).

Binding authority: `docs/specs/2026-09-12-v2-architecture-design.md`
(trust tiers §2, capability contract §6.3) and
`docs/specs/2026-10-02-v2-capability-composition.md` (identity/delegation
tokens, manifest `uses`). This spec extends the identity token contract;
it does not change delegation tokens, broker tokens or `authorize()`.

## 1. Why

The user's aim: *"ensure that the foundational capabilities and interfaces
are designed so that kubeclaw can support a wide range of agentic usage, not
necessarily that rag is built into the product."*

Today a workload learns only an opaque principal UUID. Capability and hook
identity tokens carry `sub`, `channel_instance`, `conversation_ref`
(crates/broker/src/token.rs:64-79); tool Jobs receive no identity token at
all. A third-party capability therefore cannot scope data to the user's
groups, show or log who the user is, or judge how strongly the user was
authenticated. Every capability that authorizes or filters data (RAG over
org information being the motivating probe) is blocked, and the only
workaround — an out-of-band lookup with its own credentials — bypasses
KubeClaw's identity model.

## 2. Decisions

| # | Decision |
|---|----------|
| D1 | Principal attributes travel as **optional claims in the existing signed identity token**. No principal-lookup API. |
| D2 | A workload receives attributes only if its manifest **declares** them in `identity_claims` (minimisation for low-trust tiers). |
| D3 | Declarable: `username`, `email`, `groups`. `channel_verified` is always present when the token has a channel (absent in service mode). No status (always active at mint), no display name (not in the data model). |
| D4 | When `channel_verified` is `false`, **no** username/email/groups are disclosed — only `channel_verified: false`. |
| D5 | Groups are an array of `{ "name", "source" }`, `source` ∈ `"local"` \| `"oidc:<issuer>"` (the `group_member.source` value). |
| D6 | Optional group filter `prefixes` / `sources`. A byte budget applies to the **full encoded token**; exceeding it fails that one call closed with `identity_claims_too_large`. Never truncated. |
| D7 | Claims are carried by capability-call, hook-call and gateway-callee tokens and by a new tool-Job identity file — **not** by tool-listing tokens. |
| D8 | Gateway callee tokens describe the **original charged principal**, filtered by the **callee's** declaration; `channel_verified` comes from the original conversation's channel; D4 applies. |
| D9 | Freshness: every mint reads the database (no cache); a disabled user gets no token. Bounds are documented, not overclaimed (§5). |
| D10 | Wire: optional fields (older verifiers ignore them). Rust: `IdentityClaims` becomes `#[non_exhaustive]` and gains typed optional fields. |
| D11 | Declaring/widening `identity_claims` goes through the same admin manifest `put` as `uses` (same grants); a widening is additionally logged (§4.6). |
| D12 | Disclosed claim **names** (never values) are logged on the existing call log line. |

## 3. Wire contract

### 3.1 Identity token claims

`IdentityTokenClaims` (token.rs:64) gains four optional members. Absent means
"not declared or not disclosed". Serialisation omits absent members
(`skip_serializing_if`); deserialisation defaults them.

| Claim | JSON type | Present when | Value |
|-------|-----------|--------------|-------|
| `channel_verified` | boolean | the token has a non-empty `channel_instance` | `true` iff the channel's manifest `verification` ≠ `none` (the same predicate as `is_unverified`, policy/src/sql.rs:152, negated) |
| `username` | string | declared and disclosed | `user.username` (`svc:<cap>` for a service principal) |
| `email` | string \| null | declared and disclosed | `user.email`; `null` = declared, no email on record |
| `groups` | array of `{name: string, source: string}` | declared and disclosed | the principal's `group_member` rows joined to `group.name`, after the filter (§3.3), sorted by `(name, source)`; `[]` = declared, none |

"Disclosed" means: declared by the workload's manifest **and**
(`channel_verified` is absent, i.e. service mode, **or** `channel_verified`
is `true`).

### 3.2 Manifest declaration

`manifest-tool.schema.json` and `manifest-capability.schema.json` (the latter
also governs hook-kind capabilities) gain an optional property (absent ≡
nothing declared):

```json
"identity_claims": {
  "type": "object", "additionalProperties": false,
  "properties": {
    "username": { "type": "boolean" },
    "email":    { "type": "boolean" },
    "groups": {
      "oneOf": [
        { "type": "boolean" },
        { "type": "object", "additionalProperties": false,
          "properties": {
            "prefixes": { "type": "array", "uniqueItems": true, "minItems": 1,
                          "items": { "type": "string", "minLength": 1, "maxLength": 128 } },
            "sources":  { "type": "array", "uniqueItems": true, "minItems": 1,
                          "items": { "type": "string",
                                     "pattern": "^(local|oidc:\\*|oidc:.+)$" } }
          } }
      ]
    }
  }
}
```

`groups: false` ≡ absent. `groups: true` ≡ unfiltered. An object with
neither key is invalid (400): use `true`.

### 3.3 Group filter

A membership is included iff (`prefixes` absent **or** `name` starts with any
prefix) **and** (`sources` absent **or** `source` equals any listed source,
where `"oidc:*"` matches any `oidc:` source). Case-sensitive, byte-wise.

### 3.4 Byte budget

The minted, encoded token (the full compact JWS string) must be at most
`KUBECLAW_IDENTITY_TOKEN_MAX_BYTES` bytes (coordinator config, default
**4096**; rationale: common proxies and servers cap total request headers at
~8 KiB, and the token shares that budget with every other header). If a
token would exceed it, that **single** call fails closed:

- capability/hook call: the tool result is an error with code
  `identity_claims_too_large` (hook: the hook's existing fail-open/closed
  semantics apply to that error exactly as to any other hook failure);
- gateway callee: the `/mcp` call fails with the same code;
- tool Job: the Job is not created; the tool result is that error.

A `warn` log names the workload, the group count after filtering and the
encoded size. Nothing is truncated. The plan measures a typical token (user
with 10 groups) and records it next to the default.

### 3.5 Tool-Job identity file

When a tool declares `identity_claims`, the coordinator mints an identity
token with `aud` = the tool's registered name at Job creation and writes it
to the Job's existing per-job Secret, mounted at
`/var/run/kubeclaw/identity` (beside `token` and `delegation`). Its `exp`
equals that Job's broker-token expiry (`timeout_seconds + 15 s`). A tool with
no declaration gets no mint and no file, and is otherwise unaffected. If the
principal is disabled at Job creation, no token is minted and the tool call
fails (as for any disabled principal).

## 4. Coordinator behaviour

### 4.1 Loading

One helper, e.g. `store::identity::load_principal_attributes(pool,
principal) -> Option<PrincipalAttributes{username, email, status, groups:
Vec<(name, source)>}>`, one round trip (user row + memberships). `None` or
`status = disabled` ⇒ no token (fail closed; the caller's existing
disabled-principal path applies). Called at every mint that carries claims;
never cached.

### 4.2 Building claims

`fn principal_claims(decl: &IdentityClaimsDecl, attrs: &PrincipalAttributes,
channel_verified: Option<bool>) -> PrincipalClaims` applies, in order:
declaration → D4 suppression → group filter → sort. A broker-side
`KeyRing::mint_identity_with(…, &PrincipalClaims, …)` serialises them; the
existing `mint_identity` stays (= no claims) for listing tokens and callers
that need none. Budget check on the encoded string (§3.4).

### 4.3 Mint sites

| Site | Today | After |
|------|-------|-------|
| tool listing (turn/tools.rs:349) | identity, no claims | **unchanged** (D7) |
| capability call (turn/tools.rs ~575) | identity | identity + claims per the capability's declaration |
| hook call (turn/hooks.rs:105) | identity | identity + claims per the hook capability's declaration |
| gateway `/mcp` callee (gateway/mcp.rs:265) | identity for the charged principal | + claims per the **callee's** declaration; `channel_verified` from the original conversation's channel (D8) |
| tool Job (jobs/k8s.rs) | broker token (+ delegation) | + identity file when declared (§3.5) |

`channel_verified` source: turn mode — the turn's `channel_instance`'s
manifest verification, read when the claims are built (the same store read
`authorize()` already uses). Gateway callee — the delegation token carries
`channel_instance`; the gateway reads that channel's verification. **If that
read fails or the channel no longer exists, the mint fails closed** (no
fallback to "verified"). Service mode (empty `channel_instance`) — absent.

### 4.4 Service principals

A service principal is a `user` row with `kind = 'service'`, `username =
svc:<cap>`, `email` NULL. Declared claims therefore are `username:
"svc:<cap>"`, `email: null`, and `groups` from its `group_member` rows like
any user (normally `[]`); no `channel_verified`.

### 4.5 Admin validation

`admin/validation.rs` validates `identity_claims` against §3.2 (the JSON
schema already rejects the shape errors) and refuses an empty `groups`
object. Registry store rows and functions carry the declaration (migration:
`identity_claims JSONB` NULL on `tool_manifest` and `capability_manifest`;
NULL ≡ nothing declared).

### 4.6 Widening and audit

"Approval" in this codebase is the admin manifest `put` under the route's
existing grant (`admin:tools` / `admin:capabilities`) — exactly as for
`uses`; no new grant. On every successful put the coordinator compares the
old and new declarations in a **normal form** (`username`/`email` bools;
`groups` as `None` | `All` | `Filtered{prefixes: Option<set>, sources:
Option<set>}`) and, if the new one is wider, emits one `info` audit line
naming the workload, the actor and the added claim names. Wider means any
of: `username` or `email` false→true; groups `None`→anything;
`Filtered`→`All`; a filter dimension removed (absent = unrestricted);
a prefix or source added. Table-driven unit tests pin the comparison. A put
whose new declaration is `groups: true` (unfiltered) returns a non-fatal
warning in the response body (`warnings: ["identity_claims.groups is
unfiltered; principals in many groups may exceed the token budget"]`).

### 4.7 Logging

The existing per-call log line (capability call, hook, callee, Job create)
gains `identity_claims = [..names..]` (e.g. `["channel_verified","username",
"groups"]`). Values are never logged.

## 5. Freshness (documented bounds)

- Local groups, `username`, `email`, user suspension: effective for every
  token minted after the change; a token already minted stays valid until
  its `exp` (≤ 60 s for capability/hook tokens, ≤ 35 s for gateway callees).
- IdP-sourced groups (`oidc:<issuer>`): as fresh as the last reconciliation —
  each OIDC login (auth/mod.rs:134) and each verified inbound carrying an
  OIDC JWT (channel/mod.rs:894). A removal at the IdP is not visible until
  then; scheduled and background turns use the last reconciled state, which
  can be older than the user's last interaction. Tighter IdP freshness is a
  recorded follow-up gap, not claimed here.
- Tool-Job identity file: valid for the Job's lifetime (≤ `timeout_seconds +
  15 s`); claims are as of Job creation and are not refreshed. A user
  suspended mid-Job keeps valid Job claims until `exp`.
- Workloads must not cache claims beyond `exp`.

## 6. Rust verifier surface

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct IdentityClaims {
    pub principal: String,
    pub channel_instance: String,
    pub conversation_ref: String,
    pub channel_verified: Option<bool>,
    pub username: Option<String>,
    /// None = not disclosed; Some(None) = declared, no email on record.
    pub email: Option<Option<String>>,
    pub groups: Option<Vec<GroupClaim>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct GroupClaim { pub name: String, pub source: String }
```

`verify_identity` populates them; every existing caller keeps working (they
only read fields). Wire deserialisation must distinguish an absent `email`
from `"email": null` (e.g. a `double_option` serde helper).

## 7. Author contract (docs/capability-author-guide.md, new §5c)

Documents: declaring `identity_claims` (with the schema and examples incl.
a prefix filter); every claim, its typing (absent / `[]` / `null`);
D4 (unverified channels disclose nothing but the flag — never authorize on
missing claims as if they were empty); group `source` and that a group's
trustworthiness equals its creation authority (a `local` group is created by
a KubeClaw admin; an `oidc:` group by that IdP); all freshness bounds (§5) in
one place; the tool-Job file, its `aud`, and that a downstream service
verifying it with `GET /keys` must check `aud` itself (the audience check is
the replay defence); the budget and `identity_claims_too_large`; never cache
beyond `exp`.

## 8. Reference vehicle

`reference/capability-echo` echoes the verified claims it received (as JSON
in its tool result) so the e2e can assert on them, and `reference/
tool-workspace-read` (or a minimal existing tool) echoes the identity file's
verified claims. Vehicles only — no product logic.

## 9. Tests

### 9.1 Unit
- mint/verify round trip with every claim; absent vs `[]` vs `null` survive
  the round trip; an old-shape token still verifies (compat); a token with
  unknown extra claims still verifies.
- `principal_claims`: each declaration combination; D4 suppression; filter
  (prefixes, sources, `oidc:*`, both); sort order.
- budget: under/over at the boundary; over ⇒ `identity_claims_too_large`.
- widening normal form: table-driven (incl. `true` vs filter, prefix-set
  containment, removed dimension, narrowing ⇒ not wider).
- schema validation: valid/invalid shapes, empty `groups` object refused.

### 9.2 Integration (real Postgres via `kubeclaw-test-support`)
- user with an IdP group and a same-named local group ⇒ both appear with
  distinct sources; prefix and source filters.
- disabled user ⇒ no token (capability call fails, tool Job not created).
- service principal ⇒ exact fixture `{username:"svc:<cap>", email:null,
  groups:[]}`, no `channel_verified`.
- unverified channel ⇒ only `channel_verified:false`.
- gateway callee: claims per the callee's declaration for the original
  principal; unverified original channel ⇒ suppression; channel lookup
  failure ⇒ fail closed; the caller never receives the callee's token.
- listing tokens carry no claims.
- budget: a user over budget fails while another user succeeds on the same
  capability.
- IdP freshness bound: group removed at the IdP without reconciliation still
  appears (pins §5's documented bound).
- admin put: widening emits the audit line; unfiltered `groups: true`
  returns the warning; narrowing emits nothing.

### 9.3 End to end (minikube, existing harness)
- OIDC user with IdP groups on a verified channel: capability-echo (declares
  username + groups with a prefix filter) receives exactly those claims;
  a tool declaring email receives the identity file with email; an
  undeclared claim never appears.
- unverified channel: the same capability receives only
  `channel_verified:false`.

### 9.4 Mutation checks (atomic mutate/test/restore + touch)
1. Disable D4 suppression ⇒ unverified-channel tests fail.
2. Fall back to `channel_verified: true` on lookup failure ⇒ callee
   fail-closed test fails.
3. Truncate instead of failing over budget ⇒ budget test fails.
4. Add claims to listing tokens ⇒ listing test fails.
5. Use the caller's declaration for a callee ⇒ callee provenance test fails.

## 10. Accepted risks (continue PROJECT-STATE §4 numbering)

- IdP group freshness bounded by reconciliation (§5) — follow-up: on-demand
  or periodic reconciliation for background turns.
- Tool-Job claims valid for the Job lifetime (§5).
- Group trust equals its creation authority; a KubeClaw admin can create a
  `local` group with any name (mitigated by `source`).

## 12. Plan-time corrections (2026-10-04, binding; supersede the sections cited)

- **C1 (§3.5, §7, §9): tool-Job identity audience is `tool:<name>`, not the
  bare tool name.** Tool and capability names are unique only per kind, so a
  bare-name `aud` would let a tool Job's long-lived identity file verify at a
  same-named capability (cross-kind replay). Registered names match
  `^[a-z0-9_]+$`, so no capability can ever expect `tool:<name>`. The author
  guide states the `tool:` prefix and that downstream verifiers check it.
- **C2 (§9.2): "same-named IdP and local group" for one user is impossible**
  (`group.name` is unique; `group_member` is keyed by (group, user)). The
  test instead pins distinct sources across groups, the same group name with
  different sources for different users, and reconcile provenance.
- **C3 (§4.3): `channel_verified` is attached to every claims-capable call
  token with a channel, declared or not** (D3 literally); attribute loading
  and the disabled check run only when something is declared. This supersedes
  D9's "a disabled user gets no token": a disabled user's in-flight turn still gets
  a flag-only token (`channel_verified` only) for an undeclared capability/hook;
  never a token that carries claims.

## 11. Out of scope

A principal-lookup API; display names or other profile attributes;
per-user tool listings; delegation-token or broker-token changes; any
capability content (RAG etc.).
