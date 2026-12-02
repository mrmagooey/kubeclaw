# KubeClaw v2 — M2a: Coordinator Runtime

Status: approved (coherence review round 3)
Date: 2026-09-12
Builds on: `docs/specs/2026-09-12-v2-architecture-design.md` (the architecture spec,
which remains the binding authority; this document specifies one subsystem of it).

## 1. Why this milestone exists

Three product scenarios were assessed independently: a Signal assistant finding
airfares; an OIDC web interface giving a RAG view of org information; and a
cybersecurity evaluation steered over Slack. All three assessors returned
"workable with named changes", and all three needed the same thing first: **a
coordinator that actually runs a turn.** M1 built every contract and the entire
security substrate, but nothing that executes a conversation.

M2a is that runtime, and nothing else. It is the prerequisite for all three
scenarios and privileges none of them.

### 1.1 The gap all three assessments found independently

Architecture spec §7 begins every turn at `Inbound` on a channel stream. There
is no way to originate a turn without a user message. Scenario 1 needs "watch
this fare and tell me if it drops"; scenario 3 needs a scan to keep progressing
between Slack check-ins. Three assessors with no shared context each identified
this, and it is not on the M2 list.

Turn origination is therefore in scope for M2a rather than deferred. Retrofitting
a scheduler into a finished turn loop is substantially more invasive than
designing it in, and the loop's structure depends on the decision.

## 2. Scope

**In:** the coordinator binary and turn loop (§7 of the architecture spec
realised); the `LlmProvider` trait with one implementation (Anthropic Messages,
brokered); (since multi-LLM 7a there is a second, `openai_chat`: see `docs/specs/2026-12-02-v2-multi-llm.md`); the Kubernetes Job runner; turn origination; quota enforcement; the
raw coordinator manifests needed to e2e-test all of it; the fake LLM deferred
from M1 §11.

**Out, and tracked:** MCP capability client and hooks, and capability identity
passing (M2b). OIDC, IdP group sync, web channel, structured citations (M2c).
CIDR-scoped passthrough, findings retention, Slack adapter (M2d). Signal adapter
(M2e). A packaged Helm chart — deferred, and **must be derived from this
milestone's `e2e/manifests/`** rather than written independently, because the M1
review ranked independently-written Helm as the top inheritance risk: it would
reintroduce the root-forcing bug that §5 of this document exists to avoid.

**Context-window management is deferred but is not a polish item.** M2a's own
e2e exercises a single turn and never approaches a context limit, so deferring it
does not weaken M2a's validation. Scenarios 1 and 3 — conversations spanning
hours and days — are exactly the ones that will exceed it, and they dead-end
without it. It is a **hard pre-condition for M2d and M2e**, recorded here so it
surfaces as a planned milestone rather than a late retrofit. Until then the
coordinator caps history and fails loudly; it never silently truncates.

## 3. The turn loop

The coordinator realises architecture spec §7. Two entry points converge on one
pipeline.

**Inbound-triggered** (steps 1-3 of §7): a message arrives on an authenticated
channel stream, `signed_payload` is verified when the manifest sets
`verified_identity`, and `channel:<instance>/<native_id>` resolves to a principal
or to `anonymous`.

**Originated** (§6): enters at **step 4** — load the conversation — with
`principal` and `conversation_ref` read from the schedule row. It does **not**
synthesize an `Inbound`. There is no wire payload to verify, so steps 2-3 are
meaningless for it; fabricating a `native_identity` and pretending to verify it
would corrupt the identity model that the rest of the design rests on.

From step 4 both paths are identical:

4. Load the conversation, keyed `(channel_instance, conversation_ref)`.
5. Check quota (§7 here; architecture §4.4).
6. Build the visible tool list: `(registry ∪ coordinator built-ins) ∩ principal
   grants ∩ channel ceiling`. Unauthorised tools are invisible, not denied.
7. *(hooks — M2b; no-op in M2a)*
8. LLM call via `LlmProvider`, credentials stamped by the broker.
9. On a tool call: **re-authorize**, then run it.
10. Stream deltas as `OutboundChunk`; persist; write audit rows.

Conversations live in Postgres, scoped `(channel_instance, conversation_ref)`.
That is what lets a Signal conversation resume after hours of silence, and what
keeps content fetched under one channel's ceiling from resurfacing under a
lower one.

Replies stream. `OutboundChunk` and the reference adapter's SSE rendering were
built and conformance-tested in M1; buffering instead would leave proven contract
unused.

## 4. LLM provider

```rust
#[async_trait]
pub trait LlmProvider {
    async fn complete(&self, req: CompletionRequest) -> Result<CompletionStream>;
}
```

One implementation in M2a: Anthropic Messages, per architecture spec §5.3.

**Erratum (multi-LLM 7a).** "One implementation" was true for M2a and stays here as history. Since `docs/specs/2026-12-02-v2-multi-llm.md` (scenario 7a) the coordinator has a second implementation, an OpenAI-compatible Chat Completions provider (`llm/openai_chat.rs`), and a `RoutingProvider` that picks a provider per model from `KUBECLAW_LLM_PROVIDERS` and `KUBECLAW_MODEL_ROUTES`; `AnthropicProvider` is unchanged and remains the default. The trait gained per-model capability methods (`supports_images_for`, `supports_document_for`) with defaults that call the old ones.

**The coordinator calls it through the broker**, like any other workload. The
broker remains the only component holding a plaintext secret, so compromise of
the coordinator means an attacker can *use* the LLM credential but never
*extract* it. This is the §5 invariant applied to the trusted tier rather than
excepted from it.

A tool error reaches the model as an MCP-shaped `isError` result carrying the
captured stderr tail, per architecture spec §7.2 — never swallowed, never
silently retried.

## 5. Kubernetes Job runner

The coordinator mints a capability token naming exactly the credentials the tool
manifest declares, creates a Job, awaits its result, and reaps it.

Concurrency: async, **sequential within a turn by default; the calls of one model reply that the operator marked
`parallel_safe` or listed in `parallel_tools` run concurrently up to `KUBECLAW_TURN_TOOL_CONCURRENCY`
(`docs/specs/2026-11-08-v2-parallel-tool-calls.md`)**. That pins no
thread per multi-second Job.

No warm pod pool. Architecture spec §7.1 accepts 2-5s warm / 10s+ cold and names
the pool as the upgrade path "when a real workload demands it". Scenario 1's
price-comparison fan-out is a plausible future demand; it should be measured
before it is built.

Tool Jobs carry the T3 posture the architecture spec requires: no service account
token, read-only root filesystem, non-root, and the single static NetworkPolicy.

## 6. Turn origination

### 6.1 Creating a schedule

Schedules are created by a **coordinator built-in tool, `kubeclaw/schedule_turn`**
— not an admin-API-only operation, because scenario 1 requires setting up a
fare-watch conversationally, mid-turn.

It is invoked like any tool: `authorize(principal, invoke,
tool:kubeclaw/schedule_turn)`, with an audit row. It is a coordinator built-in and
is **never** a `tool_manifest` row — that schema correctly rejects `/` in tool
names. It reaches the model through the `registry ∪ coordinator built-ins` union
in step 6.

Note this inverts the existing `kubeclaw/` precedent: capability hooks are
*hidden* from the model; built-ins are *offered* to it. Both still pass the
grants-and-ceiling intersection, so a built-in is no more reachable than any
registry tool.

**`principal`, `conversation_ref` and `channel_instance` are pinned from the
creating turn's already-resolved context. They are not tool arguments.** This is
the security crux of the whole feature. Prompt injection can ask to schedule
something, but only *as the current user, in the current conversation*. Were the
principal an argument, injected text could schedule unattended turns under
another identity, and §6.2's fire-time check would faithfully authorize the wrong
one.

The schedule's *payload* — what the fired turn is asked to do — is model-supplied
and therefore injectable. That is acceptable: a payload is instructions, not
authority, and every action it attempts is re-authorized at fire time against the
pinned principal's live grants, and filtered by the visible tool list.

Triggers are **cron and one-shot only**. "Tell me if the fare drops" is a
scheduled turn that *decides*; a condition-evaluation engine is a separate
product and is not built here.

### 6.2 Firing a schedule

Fire-time authorization is a **fresh `authorize()` against current state**, never
a decision captured at schedule time. Architecture spec §7 step 9 already
establishes this precedent for inline tool calls, and an unattended self-firing
action is precisely what the audit trail exists to catch.

A deny **writes an audit row and marks the schedule failed**. Never a silent drop.
The deny cases are:

- the principal's grant was revoked
- the principal was deactivated
- the channel instance's ceiling narrowed to exclude the action
- the channel instance was deleted
- **the conversation was deleted or garbage-collected**

The last deserves its reasoning. Architecture spec §7 step 4 says "load *or
create*", which is right for an inbound turn — a user messaging fresh deserves a
new conversation. For an originated turn the conversation is the *premise*: a
fare-watch with no history has lost the thing it was watching. Silently
recreating it would contradict the "never a silent drop" rule this section
establishes for every other case.

### 6.3 Delivery

**At most one undelivered result per schedule.** A firing is suppressed, and
logged, while a prior result for that schedule is still pending delivery. On
reconnect the pending result delivers; the next scheduled firing then runs fresh.

Suppress rather than supersede, deliberately: superseding means paying for an LLM
turn plus tool Jobs that nobody receives, once per interval, for as long as a
phone stays off. Delivery itself reuses architecture spec §7.2's existing buffer,
redelivery and `turn_id` deduplication — an originated turn needs no second
delivery-pending state.

## 7. Quota enforcement

The `quota_bucket` tables exist from M1; M2a wires them up. A token bucket per
principal and per channel instance is checked alongside `authorize()`, covering
LLM turns and tool invocations.

Quota also bounds schedule creation and schedule firing, which is what keeps a
model that can create recurring background work from creating recurring
unbounded spend.

## 8. Manifests

Raw manifests are M2a deliverables, in `e2e/manifests/`:

- coordinator `Deployment` — T0, with its own egress policy (Postgres, K8s API,
  broker, capabilities), not exempt from the model it enforces
- `Role`/`RoleBinding` for Job creation and pod status, own namespace only
- `Service` for gRPC `:9000` and blob `:9001`
- the T0 NetworkPolicy

Without these there is no e2e coverage for the Job runner, violating architecture
spec §12 — and the alternative is someone writing ad-hoc coordinator YAML under
time pressure, which is the unreviewed-manifest failure mode the M1 review ranked
as the top inheritance risk.

## 9. Accepted risks

1. **A permanently-broken-but-undeleted channel wedges its schedules.** §6.3's
   suppress-while-pending rule means one undelivered result blocks further
   firings indefinitely if the channel never recovers and is never formally
   deleted. This is logged and auditable rather than silent, and is the same
   shape as the architecture spec's other accepted risks. Revisit if it bites.
2. **A schedule's payload is model-supplied and therefore injectable.** Bounded
   by fire-time re-authorization and tool-list filtering (§6.1), but an injected
   payload can cause a turn the user did not intend, later, unattended.
3. **No explicit per-principal schedule count cap.** Quota bounds the *rate* of
   creation and firing, which bounds cost. A count cap is cheap to add if the
   rate bound proves insufficient.
4. **Signature verification is not implemented.** `signed_payload` is never
   verified; `channel_manifest.verified_identity` is never read except by the
   fail-closed guard added in the M2a closeout. Any channel needing verified
   end-user identity must wait for M2c, when Slack and Signal bring real
   signing schemes to validate against. Consequence today: a channel adapter
   that is authenticated can assert any `native_identity` linked to its own
   channel instance — bounded by that channel's RBAC ceiling, but unverified
   within it. Mitigated by the closeout guard, which refuses turns outright on
   any channel whose manifest demands verification.
5. **The anonymous-principal fallback is not implemented.** Architecture spec
   §4.2 and §7 step 3 require an unresolved identity to become the built-in
   `anonymous` principal with a conversation and zero tools. The coordinator
   rejects the turn instead. No `anonymous` principal row or sentinel exists
   (see the doc comment on `resolve_principal` in `crates/store/src/lib.rs`,
   which names the coordinator as the owner of this fallback). Deferred to
   M2b. Consequence: an unlinked user gets an error rather than a degraded,
   tool-less session.
6. **Feature negotiation is inert.** Architecture spec §6.1 requires that a
   channel declaring `streaming: false` receive one buffered `OutboundEnd`
   rather than each adapter faking it. `ConnectionRegistry::features()` is
   called only by its own unit test; production streams unconditionally.
   Deferred to M2b. Consequence: a non-streaming adapter must discard chunk
   messages itself, which the M1 reference HTTP adapter already does — so no
   adapter is broken today, but the contract is not enforced by the
   coordinator.

## 10. Testing

Unit, integration and e2e, per architecture spec §12.

- **Unit** — fire-time deny cases (each of the five), schedule-creation argument
  pinning (that a supplied `principal` argument is *ignored or rejected*, never
  honoured), suppress-while-pending, tool-list union with built-ins.
- **Integration** — the loop against a real Postgres, a fake channel, a fake Job
  runner, and the trait-level fake LLM.
- **E2E** — the vertical slice M1 structurally could not build: a real channel
  adapter → the real coordinator → the HTTP fake LLM through the broker → a real
  tool Job → a reply rendered back to the adapter. Plus an originated turn firing
  on a schedule and delivering.

For every "X did not happen" assertion, assert the positive control in the same
test. Five tests in M1 passed while verifying nothing — input normalised before
reaching the code under test, a timeout so tight the container never started, a
`send()` succeeding regardless of the peer, a detector that could not distinguish
its target from the background, and a constant compared against itself. That
class is the one to design against.
