# M2b — Capabilities: MCP client, hooks, and identity passing

**Status:** approved by coherence review (3 rounds) plus an explicit user
decision on the two residual items. Branch `feat/v2-m2b-capabilities`, off
`v2` at `cc97857`.

**Spec authority:** `docs/specs/2026-09-12-v2-architecture-design.md` governs.
Where this document and the architecture spec disagree, the architecture spec
wins and this one is wrong.

## 1. What M2b is

The capability half of the user's original ask: *"a set of 'capabilities' that
are long running systems that augment the agent conversation (eg rag,
transcription, mcp)"*.

**In:** the MCP capability client; hooks at turn-loop steps 7 and 10;
capability identity passing. Plus the two M2a accepted risks explicitly
deferred here: the anonymous-principal fallback (M2a §9.5) and
feature-negotiation degrade for non-streaming channels (M2a §9.6).

**Out, and tracked:** OIDC, IdP group sync, web channel, structured citations
(M2c). CIDR-scoped passthrough, findings retention, Slack adapter (M2d).
Signal adapter (M2e). Context-window management remains a hard pre-condition
for M2d/M2e, unchanged.

**Explicitly NOT delivered, so nobody mistakes "M2b done" for "RAG works":**
this milestone ships the *client*, not capability images. RAG and transcription
are structurally enabled — RAG fits `on_turn_pre` (fail-open, matching §6.3's
"a RAG outage degrades the answer"), transcription fits `on_attachment`
(fail-closed, the spec's own example) — but no RAG or transcription capability
image ships here. The coordinator is dial-only; it does not deploy capabilities.

> **Amended 2026-10-16 (#114):** this paragraph describes M2b as delivered and is kept as written. Since then the repository ships
> three reference capability images under `reference/` (`capability-echo`, `capability-external`, `capability-summarise`). They are
> reference implementations, not a RAG or transcription product; the coordinator is still dial-only.

## 2. The MCP client

A `CapabilityClient` trait, mirroring the existing `LlmProvider` and `JobRunner`
traits, with a minimal implementation of `initialize`, `tools/list` and
`tools/call` over MCP streamable-HTTP. The coordinator is a capability's only
client (§6.3) and dials it directly — T0 egress already permits this.

The trait exists so the implementation is swappable. **Bail-out trigger,
recorded because a hand-rolled client against a spec built for third-party
interop is the riskiest choice in this milestone:** the reference capability
*and one named real off-the-shelf MCP server* must both pass the conformance
suite. If either does not, switch the implementation to the `rmcp` SDK. The
off-the-shelf server must be named in the plan, not chosen afterwards —
otherwise the gate is unfalsifiable.

Every request carries an explicit timeout. Per-turn listing across N
capabilities runs concurrently under one overall budget. A capability that is
unreachable *or* times out has its tools omitted from the turn and the fact
logged (§7.2, fail open). This is not optional polish: an unbounded outbound
call from the turn loop is a defect class this codebase has already shipped
once (`9d1acd0`).

## 3. Tool naming and dispatch

Capability tools are qualified `<capability>__<tool>`. The `/` character is
reserved **exclusively** for coordinator-owned names — hooks (`kubeclaw/on_*`)
and built-ins (`kubeclaw/schedule_turn`) — so the coordinator and capability
namespaces are disjoint by construction rather than by a checked reserved word.
A capability legitimately named `kubeclaw` is therefore harmless.

**Dispatch is always a map lookup, never a string split.** When the coordinator
lists tools it builds `qualified_name -> (capability, raw_tool_name)`. Splitting
the composite back apart is ambiguous — capability `a` with tool `b__c` and
capability `a__b` with tool `c` both qualify to `a__b__c` — so the map is the
only supported direction and the ambiguity never arises.

Collision handling: if two capabilities in one turn produce the same qualified
name, **both tools are omitted and the collision is logged**. Shadowing one
would let the model invoke a tool believing it is a different one, which is
authorization-adjacent confusion; omission matches the existing "unauthorised
tools are invisible, not denied" rule. Build the map in two passes (collect
producers per key, then drop any key with more than one) so detection cannot be
defeated by insert order.

*Recorded limitation:* this is a per-turn, per-principal runtime check. Two
honestly-registered capabilities can collide and stay undetected until some
principal is granted both, at which point both tools vanish with only a log
line and no audit row. An all-pairs check at registration time would catch it
earlier and is a cheap follow-up, not in M2b.

## 4. Authorization

Per capability, resource `capability:<name>` — the form the architecture spec
already names (§4.3). Checked at step 6 when building the visible tool list and
re-checked at step 9 before dispatch, exactly as registry tools are.

Authorization and identity answer different questions and are not in tension:
authorization asks *"may this principal reach `capability:<name>` at all"*;
identity asks *"which principal is this specific call for"*. "Which user did a
capability act for" is answerable from the coordinator's own audit rows with no
capability-side bookkeeping.

## 5. Capability identity passing

The coordinator mints a short-lived token **per MCP call**, from the pinned
turn context, asserting `principal`, `channel_instance` and `conversation_ref`.

Identity is **never** passed in MCP call arguments. Arguments are
model-influenced; putting identity there reopens precisely the
prompt-injection-to-impersonation hole M2a closed.

Three properties make this safe, and all three are required:

1. **Capabilities hold verify-only key material.** `KeyRing` as it exists today
   always carries `active_signing_key`; handing it to a capability would give
   T2 — semi-trusted, possibly third-party code — the coordinator's private key,
   with which it could mint *broker credential tokens* for anything the
   catalog allows. M2b adds a verify-only form and distributes only that.
2. **A `typ` claim** (`"broker"` | `"identity"`) that verification **requires**
   to match the expected purpose. `Claims` today has no purpose tag; two
   structurally different token kinds signed by one key with no binding is
   token confusion waiting to happen.
3. **An `aud` claim** naming the capability, so a token minted for capability A
   cannot be replayed by A against capability B.

**Key distribution and rotation.** The broker publishes the verify-only key set
at an unauthenticated endpoint (JWKS-style; verification keys are public by
definition). Capabilities fetch at startup and refresh on unknown `kid`.
`KeyRing::rotate()` only ever *adds* keys, so refresh-on-unknown-kid covers
every operation the key model supports. T2 already has broker egress and
nothing else, so this adds no trust-tier edge, and the single static
NetworkPolicy structurally prevents a compromised capability from fetching keys
from anywhere else.

*Accepted risks, recorded rather than left implicit:*
- A capability needing no credentials at all previously had **no** functional
  dependency on the broker. It now does, because verification is fail-closed.
  Reasonable given the broker is already central, but it is a new coupling.
- Startup behaviour when the broker is unreachable is retry-with-backoff; an
  unready capability simply has its tools omitted per §7.2 until it comes up.
- **Revocation** cannot propagate via refresh-on-unknown-kid, because a revoked
  `kid` is not unknown, it is newly invalid. This inherits an existing
  limitation — `KeyRing` has no revoke operation at all today — and is not
  introduced by M2b.

## 6. Hooks

Exactly as the architecture spec defines them (§6.3), at the turn-loop
positions it defines (§7 steps 7 and 10):

| Reserved name | When | Returns | `on_error` |
|---|---|---|---|
| `kubeclaw/on_attachment` | step 7, first | derived content (e.g. transcription) | fail_closed |
| `kubeclaw/on_turn_pre` | step 7, after | context to inject | fail_open |
| `kubeclaw/on_turn_post` | step 10 | ignored | fail_open |

`on_error` is **fixed per hook type** by the table above. There is no
per-capability override: `capability_manifest.hooks[]` is a flat array of
reserved names (`crates/proto/schemas/manifest-capability.schema.json`) with
nowhere to carry one, and the architecture spec pins these as defaults of the
hook *kind*. An override would require a schema migration for no requirement
anyone has stated.

**RESOLVED** (gap/attachments milestone, `docs/specs/2026-09-27-v2-attachments.md`).
The blob endpoint this paragraph called "does not exist" is now bound on
`blob_bind` (:9001); `Inbound.attachments` is threaded into the turn loop,
ownership-checked, and `on_attachment` now runs for real at step 7 — fail-closed
behavior is proven end to end against a real capability
(`reference/capability-echo`'s `kubeclaw/on_attachment` hook), not just the fake.

Hooks are discovered at `tools/list` — any `kubeclaw/`-prefixed tool a
capability reports becomes a hook and is hidden from the model — and the whole
`kubeclaw/` prefix stays reserved at registration so a capability cannot smuggle
itself one.

**Attachment content.** Capabilities receive content inline in the MCP call
using MCP's native image and audio content blocks (§6.5); blobs live in
Postgres `bytea` (amended 2026-09-27, A1 — see the attachments spec) and T2
cannot reach the coordinator to fetch them anyway. M2b sets an
explicit **inline-content ceiling** for what the coordinator will inline into an
MCP call. This is distinct from `Features.max_message_bytes`, which is an
*inbound* channel wire cap and does not bound outbound inlining. Content over
the ceiling fails the `on_attachment` hook per its fail-closed policy, with a
clear error — rather than attempting a very large base64 JSON POST.

## 7. The anonymous principal (M2a §9.5, deferred here)

Architecture §4.2 and §7 step 3: an unresolved identity resolves to the
built-in `anonymous` principal with a conversation and zero tools. Today the
coordinator rejects the turn instead, and no `anonymous` row or sentinel exists.

M2b seeds a real `user` row with a fixed UUID, status active, holding **zero
grants**. A sentinel with no row would break foreign keys on conversations and
audit rows; with zero grants, "a conversation and zero tools" falls out of
ceiling RBAC rather than needing a special case anywhere in the turn loop.

**Quota fails closed for anonymous.** `check_and_consume` today treats a missing
`quota_bucket` row as *unrestricted*, by documented design — quota is opt-in and
there is no bucket-provisioning flow. That is defensible for a named principal
an operator chose to create. It is not defensible for a single shared identity
representing every unauthenticated stranger on every channel: with no bucket
row, anonymous traffic would be entirely unbounded.

So for the anonymous principal specifically, **a missing bucket denies**. Named
principals keep today's opt-in behaviour unchanged. This needs no provisioning
flow and cannot be silently misconfigured away.

**Operator consequence, stated plainly so it is not a field surprise:** with
this in place, anonymous can complete **no turn at all** until an operator
provisions a quota bucket for it — either per-channel, or on the
`ANONYMOUS_PRINCIPAL` UUID. That is the intended reading of fail-closed, not an
oversight: unauthenticated traffic is exactly the traffic that should not run
unbounded by default, and an operator enabling anonymous access is making a
deliberate decision that deserves a deliberate budget. But it does mean
"anonymous is enabled" and "anonymous works" are two separate operator actions,
and the first without the second looks like a broken fallback rather than a
denied one. Whatever surfaces quota denials must make that distinguishable.

## 8. Feature-negotiation degrade (M2a §9.6, deferred here)

Architecture §6.1 requires that a channel declaring `streaming: false` receive
one buffered `OutboundEnd` rather than each adapter faking it.
`ConnectionRegistry` already records `Features`; `RegistryOutboundSink` today
streams unconditionally and `ConnectionRegistry::features()` is called only by
its own unit test.

`RegistryOutboundSink::send_chunk` consults the registered instance's declared
`streaming` and suppresses `OutboundChunk` when it is false; `send_end` already
carries the full text, so no buffering is added.

## 9. Testing

Unit, integration and e2e, per architecture §12 and the standing project rule
that **every "X did not happen" assertion carries a positive control in the same
test**.

- **Unit:** the qualified-name map including the `a__b__c` collision case;
  `typ`/`aud` claim verification including cross-capability replay rejection;
  hook failure policy per kind; the inline-content ceiling; anonymous quota
  fail-closed *with* a positive control that a named principal is still
  unrestricted.
- **Integration:** an in-process fake MCP capability — tool listing, hook
  discovery and hiding, dispatch, timeout and fail-open, identity token
  verification.
- **E2E:** a reference capability serving `/mcp` with one ordinary tool and one
  `kubeclaw/on_turn_pre` hook, on the live cluster, proving both paths. Plus the
  named off-the-shelf MCP server as the §2 bail-out gate.

## 10. Accepted risks

1. **Capability-name collisions are detected per turn, not at registration.**
   Two honestly-registered capabilities can collide undetected until a principal
   holds both; both tools then vanish with a log line and no audit row.
2. **Capabilities now depend on broker reachability** to verify any identity
   token, including capabilities that need no credentials.
3. **Key revocation cannot propagate** via refresh-on-unknown-kid. Inherited
   from `KeyRing`, which has no revoke operation.
4. **The hand-rolled MCP client may prove non-conformant** against real
   third-party servers. Bounded by the §2 bail-out gate, which must name its
   off-the-shelf server up front.
5. **M2b ships no RAG or transcription capability image** — only the client and
   hooks that make them possible.
6. **RESOLVED** (gap/attachments milestone, `docs/specs/2026-09-27-v2-attachments.md`).
   `on_attachment` now fires in a real turn: the blob endpoint it depends on
   is bound, and fail-closed behavior is proven end to end against a real
   capability, not just a fake. See §6.
6. **The §2 bail-out gate passed once, and is not reproducible from this
   repo.** The hand-rolled `HttpMcpClient` was proven against the MCP
   project's own "Everything" conformance server (`modelcontextprotocol/
   servers`, tag `2026.8.31`, `streamableHttp` transport) — listed and called
   its `echo` tool through a full production turn, unmodified client, vendor
   server source unmodified. But the published `mcp/everything` image predates
   `streamableHttp`, so the image had to be built locally, and neither it nor
   the driving test is committed. The gate is therefore a documented
   historical result rather than a standing check: it cannot be re-falsified
   when the client changes. Naming the server up front was meant to make the
   gate falsifiable, and a non-reproducible pass is weaker than intended.
   Consistent with this repo having no CI at all (the M2a final review's top
   finding) rather than a new gap — but it should become a real check when CI
   does, since the risk it guards is precisely that the client drifts out of
   conformance without anyone noticing.
