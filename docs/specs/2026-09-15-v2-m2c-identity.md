# M2c — Identity: local accounts, OIDC, the admin surface, and a web channel

**Status:** approved after three coherence-review rounds plus two explicit user
decisions on scope. Branch `feat/v2-m2c-oidc-web`, off `v2` at `6ab299f`.

**Authority:** `docs/specs/2026-09-12-v2-architecture-design.md` governs. Where
this document disagrees with it, this document is wrong.

## 1. What M2c is, and why it is this shape

The user's request says: *"multi-user, enabling **both local user accounts and
oidc integration**"*. Today neither exists. `user.password_hash` is written by
no code and read by no code. `Inbound.signed_payload` has been unread since M1.
Architecture §8's CLI and REST API — the surface those credentials would
authenticate against — was amended into M2 and then built by neither M2a nor
M2b.

Three review rounds rejected narrower versions of this milestone, and the
reason each time was the same: a mechanism with no consumer cannot be
falsified.

- Round 1 killed "OIDC verification alone, web adapter deferred": OIDC
  Authorization Code + PKCE is a browser-redirect flow, so only a web channel
  can complete it. Verification with the adapter deferred verifies a payload
  nothing can produce.
- Round 3 killed "OIDC + web adapter": it served half the stated requirement
  and never said so, which is the same complete-by-redefinition failure M2a's
  own final review caught.

**In:**
1. The coordinator **admin surface** — CLI and REST (architecture §8),
   authenticating **local accounts and OIDC alike**. This is what makes both
   credential types real, and it gives OIDC a consumer independent of any
   channel.
2. **Local account authentication** — `password_hash` finally written and
   verified (argon2, already a dependency).
3. **OIDC ID-token verification in the coordinator**, giving
   `verified_identity`/`signed_payload` their first real implementation and
   retiring M2a's fail-closed placeholder guard.
4. **IdP group sync** from the `groups` claim.
5. A **web channel adapter** completing Authorization Code + PKCE.
6. **Broker body- and basic-position credential stamping**, which OIDC's token
   exchange needs and which has returned `501 Not Implemented` since M1.

**Out, and tracked:** structured citations (a rendering concern of the adapter,
deferred). CIDR-scoped passthrough, findings retention, Slack (M2d). Signal
(M2e). Context-window management remains a hard pre-condition for M2d/M2e.

**No web UI, ever, in v2** (§8). The web *channel* is an adapter serving an
API; it is not a UI, and this milestone does not add one.

## 2. Authentication

**Local accounts.** argon2 over `user.password_hash`. The install already
refuses to start without an admin credential (§8's invariant, honoured since
M1's seed CLI); this milestone adds the verification path that makes the stored
hash mean something.

**OIDC.** Authorization Code + PKCE. The **coordinator verifies the ID token**,
never the adapter — an adapter that validates and then asserts an identity puts
the coordinator back to trusting an unverified claim, which is exactly the hole
M2a's guard exists to block.

An ID token reaches the coordinator in `Inbound.signed_payload`. Which
verification scheme applies is dispatched on `channel_manifest.type`.

**A token that fails verification rejects the turn.** It never downgrades to
`anonymous` — a verification failure that silently becomes a weaker identity is
worse than the guard it replaces.

## 3. Egress: JWKS and the token exchange

The coordinator cannot reach the internet. T0 egress is Postgres, K8s API,
broker, capabilities and restricted-DNS, and `restricted-dns`'s Corefile has no
`forward` plugin at all — it resolves `cluster.local` only (§3.2). This is
deliberate, and OIDC does not get an exception: **manifests cannot declare raw
egress hosts** (§3.1).

So both outbound OIDC calls go **through the broker**:

- **JWKS fetch** — a `credential_ref: None` passthrough catalog entry. Needs no
  credential and no new broker code.
- **Token exchange** (`/token`) — a **credentialled** catalog entry, so the
  **OIDC client secret lives in the broker and never enters the T1 adapter**.

That second one requires broker work this milestone must build. `proxy.rs`
today returns `501 Not Implemented` for `CredentialPosition::Body`, and the
`Header` path hardcodes `Bearer {secret}`. An OAuth2 token exchange needs the
secret as a form field or as HTTP Basic auth. Both stamping modes are in scope.

Keeping the secret out of a T1 pod preserves the architecture's central claim —
the broker is the only component holding plaintext secrets — and narrows what a
compromised adapter can do: it can still replay an ID token it legitimately
received, within that token's validity, but it cannot obtain new ones.

JWKS is cached per issuer and refreshed on unknown `kid`, the same pattern M2b
established for capability key distribution.

## 4. Group sync

Membership is reconciled from the `groups` claim at each login.

`group_member` gains a **`source`** column (`'local'`, or `'oidc:<issuer>'`).
Both halves of reconciliation are specified, because specifying only one is how
the previous revision reopened the bug it claimed to close:

- **Delete:** only rows whose `source` matches the issuer currently syncing.
  Admin-assigned (`'local'`) memberships are never touched by any sync, and two
  issuers cannot clobber each other.
- **Insert:** `ON CONFLICT DO NOTHING`. When a claim names a group the user
  already holds locally, the existing `'local'` row **stands**. The natural
  alternative — `DO UPDATE SET source = excluded.source` — would silently
  reassign provenance, and the next reconcile would then delete an
  administrator's grant. First writer wins, and the winner keeps its
  provenance.

## 5. Unknown OIDC subjects

A verified subject with no `user` row **auto-provisions one, with zero grants**.
Safe because grants are allow-only and a channel is a ceiling, never a grantor:
a new user gets a conversation and nothing else until an admin grants
something — the same posture `anonymous` already has.

**Never auto-linked by email.** `user.email` has no UNIQUE constraint and
matching is on verified `(provider, subject)`. Linking on an email claim would
let one issuer claim another issuer's — or a local account's — users, which is
a worse failure than fragmentation. Linking stays a manual admin operation,
consistent with §4.1's "linking a Slack account is the same operation as
linking an identity provider".

But it is **detected**: provisioning an OIDC subject whose email matches an
existing `user.email` logs at `warn` with both user ids, so an administrator
can link them deliberately rather than discovering the split later.

## 6. Testing

Unit, integration and e2e, per architecture §12, and **every "X did not happen"
assertion carries a positive control in the same test**. This project has
shipped ten tests that passed while verifying nothing; five were found in M2b
alone, and two of those were written into the plan by the controller at
security boundaries. Every one was caught by mutation, never by reading.

Specifically required:
- Local password verification, including that a wrong password fails **and**
  that the right one succeeds.
- OIDC verification fail-closed on: unknown `kid`, bad signature, expired,
  wrong issuer, wrong audience — each paired with a positive control.
- Group reconcile: an IdP-sourced membership is removed when the claim drops
  it, **and** a `'local'` membership for the same user survives the same sync.
- JIT provisioning creates a zero-grant user, **and** an email collision is
  logged rather than linked.
- Broker body- and basic-position stamping, including that the secret never
  appears in a log line or an error.
- E2E: a real OIDC login through the web adapter into a turn, on the live
  cluster.

## 7. Accepted risks

1. A user who never logs in again keeps stale IdP group grants indefinitely —
   nothing else drives reconciliation.
2. An OIDC subject whose email matches a local account provisions a second,
   unlinked user. Detected and logged; linking is manual.
3. A compromised web adapter can replay an ID token it legitimately received,
   bounded by that token's expiry. It cannot obtain new ones.
4. `signed_payload` carries two structurally different payload types — an HMAC
   over a webhook body, and an OIDC JWT — dispatched on
   `channel_manifest.type`. This should become an explicit manifest field
   before Slack arrives in M2d.
5. Token expiry against long-running turns, clock skew, multiple issuers,
   logout and session lifetime, and adapter-to-gRPC session bridging are open
   and tracked, not solved here.
