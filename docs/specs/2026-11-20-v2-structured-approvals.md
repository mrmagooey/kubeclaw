# v2 structured tool-call approvals: approval objects, `Features.approvals`, `/v1/approvals` and admin deny

> **Superseded in part (API programme, cycle E):** the event stream described here (`GET /v1/approvals/events`: no event ids, `reset {}` and a close after a lag, a silent end when the credential fails) is now `GET /v1/approval-events` on the one stream protocol of `docs/ADMIN-API.md` "Streams" (ids and `Last-Event-ID` resume, `reset {reason}` + `snapshot` without closing, `session_expired`). Event names `approval.created` and `approval.resolved` are unchanged. D17 stands: a key without the `approvals` flag never decides, and `docs/specs/2026-12-06-v2-api-consistency.md` O10 only lets the key that started a run READ its pending approval.

Status: approved (auto-develop; design coherence review passed in round 2 after round-1 fixes to argument persistence, API
key self-approval, the SSE list/subscribe race, row/audit ordering, the delivery/decision race, the object schema and
feature scoping; round-2 state-machine rules folded into sections 4.3-4.6). Date 2026-11-20. Base: `main` @ `963e1000`.
Extends `2026-10-22-v2-tool-approval.md` and `2026-11-12-v2-tool-call-ask.md`; the text flow (`/approve <code>`,
`/deny <code>`) is unchanged.

## 1. Problem

A pending tool-call approval exists only as an in-memory registry entry and a text prompt. Nothing outside the chat can
see it, and the only way to answer is to type a command. A separate interface (a button-capable channel, an approval
dashboard, a mobile app, an integration acting for the user) cannot read what is pending, cannot act on it with a
structured request, and cannot tell "denied" from "nobody answered".

## 2. Goals and non-goals

Goals:
- A first-class approval object: an id, a state machine, an arguments digest, a durable record of every prompted approval.
- A channel feature `Features.approvals`: structured `ApprovalRequest` / `ApprovalResolved` frames and
  `CONTROL_APPROVE` / `CONTROL_DENY` decisions bound to the approval id, the arguments digest and the conversation.
- A user API on the admin listener: list, get, decide and a server-sent event stream, with the user's own credential only.
- Admin list, get and deny, and `kubeclaw-admin approval list|get|deny`.
- Reference vehicle (`reference/channel-http`), conformance, docs and tests at all three levels.

Non-goals:
- **Cross-replica wake.** The coordinator must run as exactly one replica (`deploy/base/coordinator.yaml`, "MUST stay 1":
  turn queue, ordering and cancellation are in memory; strategy `Recreate`). A decision wakes the waiting call in process,
  exactly as today. Re-open together with a multi-replica coordinator.
- Durable arguments. Arguments stay in memory, as in the original approval spec; only their digest is stored.
- Delegated approvers (anyone but the turn's principal approving; since built, see `2026-12-05-v2-delegated-access.md`: a named
  delegate holding `approvals_decide` AND the tool grant decides through `/v1/delegated/approvals/:id/decision`, D17 unchanged), an admin
  approve, parked turns or approvals that
  survive a restart, longer per-tool timeouts, webhooks, a channel-adapter UI (kc-web buttons are a separate change).
- Approving when no channel session can show the prompt (still refused as `prompt_failed`).

## 3. Decisions

| # | Decision |
|---|---|
| D1 | One table `approval_request` (migration `0070_approval_request.sql`), one row per approval whose prompt was delivered. Gated calls refused before a prompt (`no_user`, `args_too_large`, `repeat_declined`, `prompt_failed`) get no row; their audit rows are unchanged. |
| D2 | States `pending`, `approved`, `denied`, `expired`, `cancelled`; `resolution` (null while pending) is one of `channel`, `api`, `admin`, `timeout`, `turn_cancelled`, `record_failed`, `coordinator_restart`. |
| D3 | Arguments are never stored. The row holds `arguments_sha256`: lowercase hex SHA-256 of the canonical argument string (`approval::canonical_args`), the exact text the prompt shows. Pending arguments are served from the in-memory registry entry. |
| D4 | The in-memory `ApprovalRegistry` stays the wake mechanism and the single linearization point: whoever removes the entry decides. The waiting gate is the only writer of a terminal row state. |
| D5 | Each approval's row is owned by one spawned row task (4.3): insert, then exactly one resolution. Dropping the gate (turn cancel) closes the task's channel and the task resolves `cancelled`/`turn_cancelled`, so a cancel can never strand a row. |
| D6 | Resolution writes the `authz_audit` row and the `approval_request` update in one transaction. |
| D7 | Startup sweep: every `pending` row is set to `cancelled`/`coordinator_restart` before the channel listener opens. Correct only because of the single-replica, `Recreate` deployment; the sweep says so in a comment. |
| D8 | `Features.approvals = 12`. The coordinator answers `effective_features.approvals = false` for instances whose verification scheme does not cover `Inbound.control` (`matrix_event`, `signed_webhook`); every other field is echoed unchanged. |
| D9 | `CoordinatorMsg.approval_request = 7`, `CoordinatorMsg.approval_resolved = 8`; `Control.CONTROL_APPROVE = 2`, `CONTROL_DENY = 3`; `Inbound.approval_id = 14`, `Inbound.arguments_sha256 = 15`. A session with the effective feature receives the `ApprovalRequest` frame instead of the text prompt; the frame carries the same text as `prompt_text`. |
| D10 | A control decision must match: approval id, owner (as `/approve`), `conversation_ref` and channel instance, `arguments_sha256`. Every mismatch gets the reply `no_pending_approval` ("No pending approval matches that code."), identical to the text path. |
| D11 | User API on the admin listener: `GET /v1/approvals`, `GET /v1/approvals/:id`, `POST /v1/approvals/:id/decision`, `GET /v1/approvals/events`. Owner-only by principal, no grant. |
| D12 | Credentials for `/v1/approvals*`: the user's session token (`POST /authenticate`, local or OIDC), or a `kcak_` API key created with `"approvals": true` (new column `admin_api_key.approvals`, default false). Only the key's own user may set the flag (`403 approvals_key_self_only` for an `admin:users` holder creating a key for someone else); key creation already requires a session (`api_key_cannot_mint`), so a leaked ordinary key cannot mint an approvals key. Any other key gets `403 approvals_key_required`. |
| D13 | Admin: `GET /admin/approvals`, `GET /admin/approvals/:id` (grant `admin:approvals`, read; never arguments), `POST /admin/approvals/:id/deny` (`admin:approvals`, admin). No admin approve. |
| D14 | Admin deny reaches the model as `An operator declined this tool call.` (audit reason `operator_denied`, failure code `approval_declined`) and is remembered in the turn's declined memory like a decline; a repeat call in the turn gets the same text with audit reason `repeat_declined`. |
| D15 | Audit `via`: `channel:<instance>` for text and control decisions (unchanged), `api` for `/v1`, `admin:<principal uuid>` for admin deny. |
| D16 | Resolved rows older than 30 days are deleted by the existing periodic prune (constant `APPROVAL_RETENTION_DAYS = 30`). |
| D17 | Invariant: the credential that runs a turn's tool calls can never decide them. Workloads, tools and capabilities hold delegation and service tokens, which the admin listener refuses; the workload gateway has no decision route; `/mcp` keeps refusing gated and asked calls. |

## 4. Behaviour

### 4.1 The approval object

The same fields on the wire (proto `Approval`) and in JSON. Timestamps are RFC 3339 UTC strings. Evolution is additive.

| Field | Type | Notes |
|---|---|---|
| `id` | UUID string | |
| `state` | string | D2 |
| `resolution` | string or null | D2; null while pending |
| `tool` | string | qualified: registry name or `<capability>__<tool>` |
| `source` | `{kind: "registry"\|"capability", capability?: string}` | |
| `reasons` | array of `{kind, guard?, message?}` | `kind`: `requires_approval` (registry flag), `egress_profile`, `approval_tools`, `guard_ask`; `message` is the guard's sanitized reason |
| `rewritten_by` | string or null | the guard that rewrote the arguments |
| `arguments` | object | only in `GET /v1/approvals/:id` while pending; never in lists, events, admin views or resolved objects |
| `arguments_sha256` | hex string | D3 |
| `turn_id`, `channel_instance`, `conversation_ref` | string | |
| `created_at`, `expires_at` | timestamp | |
| `decided_at` | timestamp or null | |

Admin views add `user` (the principal's username). Proto: `message Approval` carries every field except `arguments`;
`ApprovalRequest { Approval approval = 1; string arguments_json = 2; string prompt_text = 3; }` where `arguments_json` is
the canonical argument string (the digested bytes) and `prompt_text` the text prompt the session would otherwise get;
`ApprovalResolved { string approval_id = 1; string state = 2; string resolution = 3; string conversation_ref = 4; }`.

### 4.2 Registry

`ApprovalRegistry` keeps one live entry per slot (unchanged) and gains an id index. An entry holds the code, owner,
deadline, the object snapshot, the canonical arguments, a `published` flag and the decision sender.

- `decide_by_code(slot, owner, code, decision)`: the text path, contract unchanged.
- `decide_by_id(id, check, decision)`: `check` names the surface. Channel control: owner, slot and digest must match;
  works on unpublished entries. API: principal and digest; published entries only. Admin: published entries only; no owner.
- `take_expired(id)`: called by the gate at the deadline.
- Every `take` rejects an entry past its deadline. A decision carries `{decision, surface, ack}`; `ack` is an optional
  oneshot through which the gate reports the recorded outcome.
- `pending_for(principal)`, `pending_all()`, `get(id)`: published entries only. These serve pending lists, the SSE
  snapshot and pending gets.
- A `tokio::sync::broadcast` channel (capacity 256) of `ApprovalEvent::{Created, Resolved}`.

### 4.3 The gate

`approval_gate` keeps steps 1-4 (declined memory, no user, argument ceiling) and then:

1. Register an unpublished entry. On collision: `prompt_failed` (no row).
2. Deliver: the `ApprovalRequest` frame if the target session's effective features include `approvals`, else the text
   prompt. Delivered means the unbuffered route returned `Delivered`. On failure: take the entry, refuse `prompt_failed`
   (no row).
3. Start the row task. It is spawned and owns the row. It inserts the pending row and reports the insert result. It then
   waits for one resolution message and writes it (D6). If its channel closes without a message, it writes
   `cancelled`/`turn_cancelled`, ordered after the insert.
   - If the insert fails: take the entry, send `ApprovalResolved{cancelled, record_failed}` to the session (feature
     only), and refuse with `internal_error` (`RECORD_FAILED_TEXT`). A decision that already arrived is overridden, and
     its ack reports `record_failed`.
4. Publish: mark the entry published and emit `Created`.
5. Wait for a decision, or the deadline. At the deadline call `take_expired`. If the entry is already gone, a decision is
   in flight: await it.
6. Send the resolution to the row task and await its result.
   - `approved`: proceed only if the transaction committed. Otherwise refuse with `internal_error`; the row task then
     retries a row-only update to `cancelled`/`record_failed`.
   - `denied`, `expired`, operator deny: refuse regardless. A failed transaction retries the row-only update once.
7. Emit `Resolved`. Send `ApprovalResolved` to the session (feature only, live best effort). Answer the decider's ack.

Turn cancel drops the gate. The entry's guard removes the entry, the row task resolves `turn_cancelled` and emits
`Resolved`, and a waiting API decider gets `409 not_pending` with state `cancelled`.

### 4.4 Channel protocol

- **Features and registration.** `Features.approvals` is echoed in `effective_features`, clamped by D8, and stored per
  session like the other features. `features_for` decides whether the frame is sent.
- **Controls.** `CONTROL_APPROVE` and `CONTROL_DENY` are handled in `prepare()` beside CANCEL:
  - after verification and the conversation-owner check;
  - refused on schemes that don't cover `control`, with `approval_control_not_supported` ("approval controls are not
    available on this channel; reply with /approve or /deny");
  - exempt from the text-size limit;
  - deduplicated by a non-empty idempotency key.
- **Replies to controls.** A control gets a reply like the text command: Start + End on its own turn id, with "Approved."
  or "Denied." or `no_pending_approval`. The reply is immediate. The real outcome follows as `ApprovalResolved`.
- **Group conversations** get the frame wherever they get the text prompt today. `prompt_text` holds the code, which
  carries the same exposure as today's text prompt. Only the owner can use the code.
- **Delivery semantics.** `ApprovalRequest` and `ApprovalResolved` are live-only. They are never stored or resent.

### 4.5 User API (admin listener)

- `GET /v1/approvals?state=`
  - Lists the caller's approvals, newest first, with keyset pagination in the admin convention.
  - `state=pending` reads the registry. Any other state, or none, reads the table.
  - A `pending` row with no registry entry (stale, after a failed write) is reported as `cancelled`/`record_failed`,
    and a best-effort update is spawned.
  - Arguments are never included.
- `GET /v1/approvals/:id`
  - Returns the object. It includes `arguments` while pending.
  - Returns `404 not_found` for a foreign or missing id, with an identical body in both cases.
- `POST /v1/approvals/:id/decision` with `{decision: "approve"|"deny", arguments_sha256}`:
  - `200`: the recorded object.
  - `202`: the pending object, if no ack arrives within 5 s.
  - `409 not_pending`: carries `state`. Covers expired, resolved, a stale row, and a cancel that won.
  - `409 arguments_mismatch`: the entry stays pending.
  - `404 not_found`.
  - The request runs under the listener's 30 s timeout. The 5 s wait fits inside it.
- `GET /v1/approvals/events` (`text/event-stream`):
  - Subscribes to the broadcast first, then sends `event: snapshot` with the caller's pending objects from the
    registry. After that it sends `approval.created` and `approval.resolved`.
  - Events carry objects without arguments.
  - A `: keepalive` comment is sent every 15 s, and the credential (including the key flag) is re-checked at each
    keepalive. The stream closes once it fails.
  - On broadcast lag it sends `event: reset` and closes; the client reconnects.
  - Limits: 64 streams per process and 4 per principal (`429 too_many_streams`).
  - The route is mounted outside the 30 s timeout layer.
  - Browser `EventSource` cannot send `Authorization`, so browsers use fetch streaming.
- **Anonymous approvals.** Approvals owned by the anonymous principal never appear, and cannot be decided over HTTP.

### 4.6 Admin

- `GET /admin/approvals?user=&state=` and `GET /admin/approvals/:id`: grant `admin:approvals`, read. The same pending and
  stale rules as 4.5 apply. Responses never include arguments.
- `POST /admin/approvals/:id/deny`: grant `admin:approvals`, admin.
  - `200`: the recorded object.
  - `409 not_pending`.
  - `404 not_found`.
  - It is logged as `admin approval deny`.
- `admin:approvals` is added to the canonical resource kinds.
- CLI: `kubeclaw-admin approval list [--user] [--state]`, `approval get <id>`, `approval deny <id>`.

### 4.7 API keys

`POST /admin/users/:username/api-keys` accepts an optional boolean `approvals` (default false). The key list and get
responses show it. The rules are in D12.

## 5. Audit

The reasons for `approval:<tool>` rows stay unchanged, plus `operator_denied`. `via` follows D15. Admin deny also writes
the tracing line. Arguments and codes are never written to rows, logs or metric labels. `approval_request` holds no
arguments.

## 6. Security

- **Decision binding.** Decisions bind to the id, the owner, and the digest of the exact arguments the human saw.
  Channel decisions also bind to the conversation.
- **Signed control.** A replayed signed message cannot become a control decision on a scheme that doesn't sign
  `control` (D8).
- **Pre-publish window.** Before publish, only a holder of the delivered prompt (code) or frame can decide.
- **No workload self-approval** (D17).
- **No operator approval.** An operator can deny but never approve. An operator who controls a user's password or IdP
  can act as that user; this was already true for every channel and is an accepted limit.
- **Constant-time comparisons.** The code and the digest are compared in constant time.

## 7. Compatibility

The change is additive. Adapters that don't declare `approvals` see no change. An older adapter never sends the new
controls, and an older coordinator refuses them as `unsupported_control`. The migration adds a table and a defaulted
column. CHANGELOG entry: Added.

## 8. Tests

- **Unit:** digest; registry visibility, `take` and deadline races; JSON shapes; control parsing and coverage; feature
  clamp (with every other feature echoed); prompt and frame building.
- **Integration (coordinator tests):** the store module (insert, resolve transaction, sweep, prune, stale); the gate
  (approve, deny, expire, cancel during insert, insert failure, approve-record failure); channel controls over gRPC
  (match, every mismatch identical, unsupported schemes, dedupe, group); the HTTP API (credentials and the key flag,
  `api_key_cannot_mint` regression, owner isolation, 200/202/404/409, SSE snapshot then events, caps, credential
  re-check); admin routes and the CLI. The restart sweep is covered here, not in e2e.
- **E2E:** channel-http with `declare_approvals` gets the frame and decides by control; the user API decides and its
  stream sees created then resolved; `kubeclaw-admin approval deny` refuses the call; the text path is unchanged.
- **Conformance:** an optional check, `approval_control_wellformed`.

## 9. Docs

- `channel-adapter-guide.md`: the feature, frames, controls, schemes, and group exposure.
- `ADMIN-API.md`: the user and admin routes, the stream caps, the 5 s versus 30 s timing, and the key flag.
- `INSTALL.md`: the `admin:approvals` grant, and that external approval clients need the `kubeclaw.io/admin-client` pod
  label for :9002.
- CHANGELOG, PROJECT-STATE, and `e2e/gate/affected.map`.

## Note (2026-11-24, agent run approvals)

`docs/specs/2026-11-24-v2-agent-run-approvals.md` adds durable PARKED requests (`approval_request.parked = true`, a background subagent run waiting for the owner). D2/D7 changed for them: they survive a restart, `sweep_on_start` excludes `parked` rows (it still cancels every other pending row, including foreground in-run requests), and listing, `GET /v1/approvals/:id`, the decision and the SSE snapshot read the stored rows beside the registry. Views gain `agent_run: {id, profile, mode}` and `parked`. SSE for parked rows stays process-local (D7).
