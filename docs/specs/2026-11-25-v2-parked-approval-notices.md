# v2 parked approvals: channel notices and channel decisions

Status: approved r3 (auto-develop; coherent at round 2, notes applied; the user chose "approve needs arguments" for A3). Follows cycle 7 (`docs/specs/2026-11-24-v2-agent-run-approvals.md`, P5: "a channel
notice is a follow-up"). Narrows PROJECT-STATE risk 327 ("background approvals reach no channel").

## 1. Request

User, verbatim: "What is the solution for the parked background runs?" → proposal (channel notice + `/approve CODE`
for parked requests, UI stays primary, digest-only by default) → "How would this work with the approval ui?" → "Yes".
Constraints: the security model (only the owner approves; operators deny only; decisions bound to the exact
arguments; one linearization point per request; codes are credentials), existing patterns, YAGNI.

## 2. Today (facts)

- A parked request is an `approval_request` row (`parked = true`) plus `agent_run.parked_call`; visible on
  `/v1/approvals`, its SSE stream and kc-approval-ui; decided by `decide_parked` (one transaction; owner principal or
  operator deny; digest-bound; requeues the run). Nothing is posted to the channel; no code exists for it.
- Main-turn approvals: a 6-character code (`generate_code`, 31-char alphabet) lives only in the in-memory registry;
  `/approve CODE` / `/deny CODE` is parsed in channel admission and matched by slot `(instance, conversation_ref)`,
  owner and code; failures answer "No pending approval matches that code."
- The only no-model, durable channel text path is `hook_notice` (capability-labelled `"<cap>: <text>"`, 20/hour per
  principal and capability, a 10 s worker that serves instances with a live session, at-least-once, 24 h prune).
  Background task results reach the channel through a model follow-up turn.
- A background run's context has the row's channel instance and conversation; no native identity. Anonymous principals
  never park.
- kc-approval-ui is one page at `/` (no per-request route); it proxies core JSON unfiltered; history shows
  `resolution` ("by X"). Core has no setting for the UI's address; the UI has `KCA_PUBLIC_ORIGIN`.
- Highest migration 0079, highest risk 337.

## 3. Decision log

| # | Question | Options | Chosen | Why | Conf. |
|---|---|---|---|---|---|
| A1 | Delivery path | (a) reuse `hook_notice` under a reserved name; (b) a dedicated outbox | (b): migration 0080 table `approval_notice(id, approval_id REFERENCES approval_request ON DELETE CASCADE, kind TEXT CHECK (kind IN ('created','resolved')), principal, channel_instance, conversation_ref, text, created_at, UNIQUE (approval_id, kind))`. A worker modelled exactly on `hook_notice::deliver_one` (10 s tick; only instances with a live session, re-checked after the claim; `bind_turn` + `send_start` + `send_end` under a fresh turn id; the same `RouteOutcome` values count as sent; no model call, no quota). Lock order (written next to cycle 7's): the worker takes the `approval_request` row `FOR UPDATE SKIP LOCKED` FIRST, then its notice row; it re-checks `state = 'pending' AND expires_at > now()` for a `created` notice under that lock, sends with the bind/start/end sequence bounded by a 5 s `tokio::time::timeout` (on timeout it rolls back and the row stays queued; resolvers waiting on the request lock are therefore delayed at most that long), then deletes the notice and (for `created`) sets `announced_at` in ONE commit; resolvers keep task → agent_run → approval_request → notice. A crash between `send_end` and the commit repeats the prompt (at-least-once): the duplicate carries the same code and is harmless. Wire text is prefixed `kubeclaw:`. | `hook_notice` is capability-labelled and rate-limited per capability; one lock order closes the delivery/resolution race | medium |
| A2 | When notices are sent | — | `created`: in the park transaction. `resolved`: each resolution path, in its own transaction after locking the request row, either deletes an undelivered `created` row (no follow-up: nobody saw the prompt) or, if `announced_at` is set (read via `RETURNING` on the request UPDATE), inserts the `resolved` row — except when `resolution = 'channel'` (the decider already got the Approved/Denied reply). Bulk paths (task end, erase) do this set-based (`DELETE ... WHERE approval_id = ANY(...)`, `INSERT ... SELECT`). The five paths: `decide_parked` (API, operator, channel), `resolve_one_parked` (expiry; orphan cancel), `finish_pending_of_ended_tasks_detailed` (task end), conversation erase and principal erase (A11: erase deletes notices and NEVER writes `resolved`). Delivered `resolved` rows are deleted on delivery; undelivered ones are pruned 24 h after `created_at`; undelivered `created` rows are removed by the resolution of their request (expiry included). | No stale prompts, no orphan follow-ups, every path named | high |
| A3 | Notice content and what the channel may decide | (a) full arguments; (b) tool + fingerprint; chosen by the user: approve needs arguments | Default (`KUBECLAW_APPROVAL_NOTICE_ARGUMENTS` false): "kubeclaw: A background task (profile `<p>`) is waiting for your approval to call `<tool>` (arguments fingerprint `<first 12 hex>`). Review and approve it in the approval UI[: <link>]. To refuse it here, reply: /deny CODE. Expires at YYYY-MM-DD HH:MM UTC." — `/approve CODE` is NOT accepted in the channel in this mode (the owner cannot see what they would approve). With the variable true: the notice adds the canonical arguments (same escaping and size ceiling as the main prompt) and "To allow it, reply: /approve CODE"; both commands work. Resolved: "kubeclaw: The request to call `<tool>` was approved/denied/expired/cancelled (<surface>)." | Decisions stay bound to arguments the decider saw | high |
| A4 | The code | — | Generated at park with `generate_code`; stored ONLY as `approval_request.channel_code_hash` (SHA-256 hex); the plaintext exists only in the pending `created` notice row (deleted on delivery or resolution) and the delivered message. Never in API views, SSE, logs or audit. | A code is a credential | high |
| A5 | Deciding from the channel | — | Inside channel admission's `Command::Decide` handling (made async: `approval_reply` gains an async variant so the idempotency record is written once), the registry is tried first (a live main-turn code always wins; a collision is harmless); on no match, a pending parked request is looked up by `channel_code_hash = sha256(code)` AND `channel_instance` = the command's instance AND `conversation_ref` = its conversation AND `principal` = the verified sender principal. Native identity is intentionally ignored (as `Owner` does for a real principal; a background run has none); in a shared conversation only the owning principal matches. Anonymous principals never park, so they never match. `/deny` → `decide_parked(Deny, Decider::Owner, stored digest, Resolution::Channel, "channel:<instance>")`; `/approve` → the same with Approve only when the notice carried the FULL canonical arguments within `approval_max_args_bytes` (stored at park as `channel_approve`; false in the default mode and whenever the arguments were too large to show, so the approve must happen in the UI); the decided digest is the stored `arguments_sha256` of exactly the canonical form that was rendered, otherwise the reply is "Approve this request in the approval UI." (shown only to the owning principal in that conversation, so not an oracle). Other failures: the existing single text. Operators cannot use this path. | Same transaction and owner rule as the API | high |
| A6 | Off switch and UI link | — | `KUBECLAW_PARKED_APPROVAL_NOTICES` (default true; false = no notices, no codes). `KUBECLAW_APPROVAL_UI_URL` (optional; validated at startup, fail closed: `https`, no query or fragment; separate from the UI's own `KCA_PUBLIC_ORIGIN`); notices link to `<url>#approval=<id>`. All three variables in the INSTALL env table. | Operators control channel traffic | high |
| A7 | View fields | — | `ApprovalView` gains `announced: bool` (`announced_at IS NOT NULL`). `resolution` already records the surface (channel / api / admin / timeout / turn_cancelled). | The UI shows where it was announced and how it was decided | high |
| A8 | kc-approval-ui | — | Card: "Announced in the conversation" when `announced`; history: decided in the channel / in the approval UI / by an operator / expired / cancelled from `resolution`. Deep link: on load `#approval=<id>` scrolls to and highlights that card, fetching it by id (`/api/approvals/:id`) when not on the first page; unknown or decided ids show a short message. The fragment survives a login redirect (saved in `sessionStorage` before `location.replace('/login')`, restored after). The code is never shown. | One-page UI | high |
| A9 | Delivery failure | — | At-least-once while the request is pending: undelivered rows stay queued while the instance has no session and are dropped at the request's expiry or resolution (A2). A missing channel instance or conversation deletes the row. No retries beyond that. | A late approve prompt for a dead request is worse than none | high |
| A10 | Structured approval frames | — | Not used for parked notices (they are pinned to a live turn's session). Text only. | YAGNI | high |

| A11 | Erase | — | Conversation and principal erase delete the `approval_notice` rows of the erased conversations / principal in their transaction (mirroring `hook_notice::delete_for_conversation` / `delete_for_principal`, with counts in the erase reports) and never write `resolved` rows. | The FK cascade never fires on erase (requests are cancelled, not deleted); codes must not survive erase | high |
| A12 | Guessing codes | — | Scope already limits guesses to the owning principal in the request's own conversation. In addition, the parked fallback counts failed codes per (instance, conversation, principal) in memory (so another member cannot lock the owner out; registry-path failures are not counted) (single replica, D7): after 10 failures in 10 minutes further codes in that conversation are answered with the failure text without a lookup for 10 minutes. The lookup is an indexed hash match ordered by `created_at` (first match wins; the code is regenerated at park if it collides with another pending parked request of the same conversation). | A long-lived 6-character code | medium |
| A13 | Volume | — | No extra cap: pending parked requests are bounded by one per run, 10 per run (cycle 7 cap) and 20 running tasks per principal; documented as a residual risk. | YAGNI | medium |

## 4. Design

- **Migration 0080:** `approval_notice` table (A1); `approval_request.channel_code_hash TEXT`, `channel_approve BOOLEAN NOT NULL DEFAULT false`, `announced_at TIMESTAMPTZ`;
  partial index on `(channel_instance, conversation_ref, channel_code_hash) WHERE parked AND state = 'pending'`.
- **Store:** `park_run` inserts the `created` notice and the code hash (A2, A4); every parked resolution path deletes
  an undelivered `created` row or inserts the `resolved` row (A2); `find_parked_by_code`; the notice worker queries
  (claim, delete on delivery, mark `announced_at`, prune).
- **Coordinator:** notice rendering (A3), the worker (A1, A9), channel admission fallback to parked requests (A5),
  config (A6), `ApprovalView.announced` (A7).
- **kc-approval-ui:** labels and deep link (A8).
- **Docs:** INSTALL (notices, `/approve` for background requests, the two env vars, privacy default), PROJECT-STATE
  (risk 327 rewritten; residual risks from 338: the code lives up to the request's lifetime in the channel history; a
  6-character code over a long lifetime — mitigated by the owner/conversation match; notices need a live session),
  CHANGELOG, spec notes.

## 5. Testing

- **Store:** park writes the notice and hash; resolution before delivery deletes the notice and writes no follow-up;
  after delivery writes exactly one `resolved`; lookup by code requires instance + conversation + principal + pending;
  the worker's claim (request first) / delete / announce in one commit; a resolution racing the worker leaves either a delivered prompt plus one `resolved`, or no prompt; erase deletes notices and writes no `resolved`.
- **Coordinator:** a park posts one `kubeclaw:` notice with fingerprint and no arguments (and with arguments when
  opted in); in the default mode `/deny CODE` works and `/approve CODE` gets "Approve this request in the approval UI."; with arguments mode `/approve CODE` in the right conversation by the owner requeues and the run completes; failed-code limiter; wrong code, other
  conversation, other principal, expired → the single failure text and nothing moves; `/deny`; deciding in the UI
  after the notice → one `resolved` notice; race UI vs channel (exactly one wins; the other gets 409 / failure text);
  notices disabled → no notice, no code; offline channel → queued, dropped at expiry; the code never appears in API,
  SSE or audit.
- **kc-approval-ui:** `announced` label, decided-by labels, deep link (present, missing, decided); kca-fake support.
- **e2e:** a background run parks; the channel receives the notice; `/approve CODE` on channel-http completes the run;
  a second test decides in the API and the channel receives the resolved notice.

## 6. Round notes

Round 1 (r1 → r2, coherent: false): C1 one lock order (worker: request then notice; announce and delete in one
commit), at-least-once duplicates harmless → A1; C2 the five resolution paths and prunes → A2; C3 erase deletes
notices explicitly → A11; C4 blind approve → the user chose "approve needs arguments" → A3/A5 (`channel_approve`
stored at park); C5 async fallback inside the decide handling, registry first, identity rules → A5; C6 failed-code
limiter → A12; C7 follow `hook_notice` exactly, SKIP LOCKED, `has_session` re-check → A1; C8 URL validation, login
redirect keeps the fragment → A6/A8; C9 volume accepted → A13.
Round 2 (r2 → r3, coherent: true): notes applied — a 5 s send bound under the request lock and an expiry re-check; the limiter keyed by principal; `channel_approve` only with the full arguments within the ceiling; `announced_at` via RETURNING, no follow-up after a channel decision, set-based bulk paths; code collisions; the notice travels in `NewParkedApproval`; the worker needs a second pool connection.

Implementation notes (Task 4):
- The expiry in the notice is rendered `Expires at YYYY-MM-DD HH:MM UTC.` (with the date), not `HH:MM UTC`: a request can live up to 24 hours, so a time alone is ambiguous.
- Code collisions: the code is regenerated up to 4 attempts against the other pending parked requests of the same conversation. If all 4 collide, the request parks with no notice and no code (decided in the UI only); there is no error.
- `OutboundSink` gained `release_turn`, which releases the turn the worker bound when the send times out (5 s) or fails, so a bound turn is never left behind and the row stays queued.
- Anonymous guard: an anonymous principal never parks and the channel fallback refuses to look up a code for one, so it can never match.
- e2e (`e2e/tests/parked_approval_notices.rs`) covers the default mode (notice, `/deny`, wrong code, `/approve` refusal, API decision then one resolved notice). The arguments mode needs a coordinator env change and is covered by `crates/coordinator/tests/parked_approval_notices.rs`.
