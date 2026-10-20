# Durable channel delivery with acknowledgement (#155, #171)

Status: approved direction (user, 2026-10-19: "Build it in this round" — activate the
reserved `Ack`, opt in through a Register flag, persist undelivered outbound ends in
Postgres, redeliver on reconnect). This spec fixes the details. Revised after an
independent spec review (double delivery, mixed sessions, erasure, sanitisation, #171,
e2e driver).
Base: `v2` @ f623c84a; rebased onto v2 after triage batches A and B merge, before its gate.
Design input (code map with file:line): scratchpad `triage/c-design-input.md`.

## 1. Problem

Outbound `OutboundStart`/`OutboundEnd` frames for a disconnected adapter sit in an
in-memory queue (256 per instance, the oldest silently dropped) and are lost when the
coordinator restarts. `Ack` and adapter-sent `Error` are read and discarded
(`channel/mod.rs` session loop). An adapter cannot learn that a reply was lost, and the
coordinator cannot learn that an adapter failed to render one (#155). On a graceful
adapter stop (half-close), the coordinator stops reading at once, does not wait for
in-flight inbound handling, and so an adapter cannot tell which inbounds were taken (#171).

## 2. Goals and non-goals

Goals:
- A session that opts in gets every turn's `OutboundEnd` for its instance at least once,
  across adapter disconnects and coordinator restarts, until a session acknowledges it or it
  expires (7 days).
- The adapter can report a terminal rendering failure; the coordinator records it and stops
  redelivering.
- `OutboundStart` means the inbound's dedupe key is recorded, for running and queued turns.
- After a graceful stop, the coordinator gives in-flight inbounds of that session up to 10 s
  to be accepted or refused before it closes the stream.
- Instances whose sessions do not opt in see no change in outbound behaviour.

Non-goals: durable `OutboundStart`, `OutboundChunk`, `Presence` or `Redact` (live-only or
in-memory as today); turns killed by a coordinator crash mid-turn (still lost; their Start may
have gone out); multi-replica coordinators (one replica stays the supported topology; no
lease); encryption of stored reply text beyond the database's own at-rest protection.

## 3. Wire changes (all additive)

- `Features.acks = 9` (bool): "A coordinator never expects an `Ack` from, and never stores
  ends for, a session that did not declare this." Echoed in `Registered.effective_features`.
- `Ack` gains `Error error = 3`. `Ack{turn_id}` without `error` = this end is rendered (or
  handed to the platform successfully). `Ack{turn_id, error}` = terminal failure to render;
  the coordinator stops redelivering and records it.
- For sessions without `acks`, `Ack` stays read-and-discarded (the reference channel-http and
  channel-web already send `Ack` today). Adapter-sent top-level `Error` stays reserved and
  discarded for everyone.
- Proto comments on `Ack`, `Error` and `Features.acks` describe the above.
- `Limits.outbound_buffer_frames` stays advertised at 256; for an `acks` session it bounds
  only the in-memory Start queue, which `acks` instances do not use (§6), and the guide says so.

## 4. Opt-in state

- Ack-ness is per session: a session's `Ack` frames are honoured, and stored ends are sent to
  it, only if that session declared `acks`.
- Store-or-not is per instance: `channel_instance.acks BOOLEAN NOT NULL DEFAULT false`, set on
  every Register to the value that session declared (latest Register wins). The coordinator
  keeps an in-memory copy per instance, loaded from the database at startup and updated on
  Register, so the end path never queries the database to decide.
- Register flipping `acks` true → false marks the instance's pending rows `expired` (logged at WARN
  with the count) unless an `acks` session of the instance is still live (rolling upgrade: an old
  replica reconnecting must not discard rows a new replica will deliver); they are never sent to a
  non-`acks` session. The flag write takes the previous value from the database
  (`UPDATE … RETURNING`), not from the cache.
- Mixed sessions (rolling upgrade): stored ends go only to `acks` sessions. If the instance
  flag is true and only non-`acks` sessions are live, ends are stored and nothing is sent to
  the non-`acks` sessions until an `acks` session attaches (or the flag flips to false).

## 5. Storage (migration: next free number at rebase time)

Batch B takes 0048; this batch takes the next free number when it is rebased and checks it
then. Table:

`channel_outbound(id BIGSERIAL PRIMARY KEY, channel_instance_id TEXT NOT NULL REFERENCES
channel_instance(id) ON DELETE CASCADE, turn_id TEXT NOT NULL, conversation_ref TEXT NOT
NULL, end_frame BYTEA, state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN
('pending','failed','expired')), attempts INT NOT NULL DEFAULT 0, next_resend_at TIMESTAMPTZ NOT NULL DEFAULT now(), failure_code TEXT, failure_message TEXT, enqueued_at TIMESTAMPTZ NOT NULL
DEFAULT now(), done_at TIMESTAMPTZ, UNIQUE (channel_instance_id, turn_id))`, plus a partial
index `(channel_instance_id, id) WHERE state = 'pending'` and one on `(next_resend_at) WHERE
state = 'pending'`; and `ALTER TABLE channel_instance ADD COLUMN acks BOOLEAN NOT NULL
DEFAULT false`.

- `end_frame` is the proto-encoded `OutboundEnd` with its rich content intact (not yet gated by
  features). It is shaped for the destination session's declared features at send time (live,
  redelivery and resend alike), so a frame stored before any adapter registered is never
  permanently degraded. Starts are not stored.
- An ack DELETEs the row (no reply text kept after delivery). A failure or expiry sets
  `state`, `done_at`, and nulls `end_frame`. A pruner deletes `failed`/`expired` rows 7 days
  after `done_at`.
- Store module `crates/store/src/channel_outbound.rs`: `enqueue` (insert only if the
  conversation `(instance, conversation_ref)` still exists and is not erased; `ON CONFLICT DO
  NOTHING`; returns `Stored`, `NoConversation` or a database error), `pending_for_instance(instance, limit)` ordered by `id`, `mark_sent(id)`
  (attempts+1, `next_resend_at = now + backoff`), `ack(instance, turn_id)`,
  `fail(instance, turn_id, code, message)`, `expire_instance(instance)`,
  `expire_older_than(age)`, `prune_done_older_than(age)`, `due_resends(now, limit)`. Every
  ack/fail is scoped to the instance of the session that sent it, never trusting the frame,
  and is a no-op when the row is unknown or not `pending`.
- Erasure: `erase_core` (`crates/store/src/conversation.rs`, inside its transaction and
  advisory lock) deletes the instance's rows for the erased conversation; principal erase
  reaches conversations only through `erase_by_id` → `erase_core` (`erase_principal_rows`
  handles no conversations), so it is covered, matched by the original `conversation_ref` before it is overwritten.
  `enqueue`'s existence check prevents a turn that finishes after an erase from re-storing
  its reply.

## 6. Coordinator behaviour

- Write point: the async end path (`send_end`/`send_end_coded` around the sink's `finish`).
  For an instance whose cached flag is true, `enqueue` has three outcomes:
  - `Stored`: route through the registry to a live `acks` session if any (rules below).
  - `NoConversation` (refusal, `duplicate_delivery` and auth-refusal ends for a conversation that
    was never created, or an erased one): not durable by design; send live to a live session if
    one exists, else drop and log at DEBUG.
  - database error: log at WARN and fall back to today's in-memory path (bounded at 256) for
    that end.
- The live send of a stored end goes to the originating session when it is live and declared `acks`
  (#54), else to the most recent live `acks` session; redelivery on attach/promote goes to the
  attaching session, resends after backoff to the most recent live `acks` session; never to a
  non-`acks` one.
- A live send of a stored end that reaches a session counts as a send: the row's `attempts` and
  `next_resend_at` are advanced (by instance and turn), so the resend worker does not resend it
  before the first backoff.
- Redelivery on attach/promote sends a stored end to the new session even if this process already
  sent it to a different (now gone) session: the per-process dedupe for stored ends is keyed by
  `(turn_id, session)`.
- All sends of a stored end go through the registry so the per-process
  `(turn_id, "end")` dedupe covers the race between the live send and attach-time
  redelivery. Resends after backoff use an explicit registry entry point that bypasses the
  `delivered` set for that key. After a coordinator restart the `delivered` set is empty, so
  redelivery is allowed by construction.
- `acks` instances do not use the in-memory `pending` queue: an end with no live `acks`
  session is stored only (`RouteOutcome::Buffered` for callers, unchanged semantics); a Start
  with no live session is dropped (the end carries `conversation_ref` and is stored).
- Redelivery on attach/promote of an `acks` session: a spawned task sends the instance's
  pending rows in `id` order to that session through the registry, `mark_sent` each,
  respecting backpressure (stop at a full channel; the resend worker continues later).
  Schedules' `on_redelivered` hook fires for a redelivered end as it does today.
- Resend worker (tick 15 s): pending rows whose `next_resend_at` passed (it defaults to the
  insert time, so a row whose live send hit a full channel is picked up) are resent to the instance's
  live `acks` session; backoff `min(30 s << min(attempts, 7), 1 h)`. The same worker expires
  pending rows older than 7 days (WARN with instance and turn; no audit) and prunes done rows.
- Ack handling in the session read loop, only for `acks` sessions: spawn the store call (never
  block the loop). `Ack.error` is sanitised: `code` must match `^[a-z0-9_]{1,64}$` or becomes
  `invalid`; `message` has control characters removed, is truncated to 512 characters on a
  char boundary and is stored only in the database. One audit row per failed turn
  (`channel_delivery_failed`, instance, turn, code only); logs carry the code only. Unknown,
  repeated or non-pending acks are no-ops without audit; this covers an ack for a duplicate
  resent while the first ack was deleting the row.

## 7. Inbound side (#171), for all adapters

- Queued inbounds: the dedupe key is recorded before the queued `OutboundStart` is sent (today
  it is recorded at dequeue). If the queued wait ends without the turn running because of shutdown, a revoked
  credential or a re-link, the key is released through the existing release path; a cancelled
  queued message keeps its key (existing rule: a replay must not resurrect a cancelled message). If
  the process dies first, the release does not happen and a replay is answered as a duplicate.
  Ruling: accepted; it is the same window running turns already have, and it is documented.
- The user message row is still written later in the turn. A crash after the key is recorded
  and before that row is written loses the message, and the replay is answered as a duplicate.
  Ruling: accepted and documented in the adapter guide's delivery-guarantees section; making the
  two writes atomic is a larger change to the turn path.
- Graceful stop: the session tracks its spawned inbound handlers (a per-session counter or
  `JoinSet` in `handle_connection_body`, with a per-handler "admitted" signal fired once the
  handler has sent its Start or refusal End). On a clean EOF the session waits up to 10 s for
  all signals before detaching. On timeout it detaches anyway; handlers keep running and their
  frames follow the normal routing (stored or in-memory, or dropped for Starts on `acks`
  instances). This applies to every adapter: it only delays closing a stream the adapter itself half-closed. During the wait the
  session stays live, so frames for it go out on it normally.

## 8. Reference adapter, conformance, docs

- `reference/channel-http` declares `acks` and gains a per-conversation in-memory inbox for
  ends that have no waiting HTTP request (unsolicited ends: schedules, tasks, and any end the
  adapter has no binding for, which includes every end redelivered after the adapter
  restarted). Inbox: at most 32 ends per conversation, oldest dropped, served by
  `GET /v1/conversations/{conversation_ref}/inbox` (returns and clears the stored ends). The
  vehicle has no caller authentication, so the inbox is scoped by `conversation_ref` only; the
  guide says a production adapter must authenticate the caller. Ack rules:
  - an end delivered to its waiting request, or put into the inbox → `Ack{turn_id}`;
  - a reply end whose bound request has gone away (client disconnected) →
    `Ack{turn_id, error{code:"recipient_gone"}}`;
  - a repeat of a turn it already acked → `Ack{turn_id}` again, without rendering twice.
  channel-web keeps today's undeclared behaviour.
- Channel conformance kit: deferred (not in this batch); the guide describes the obligations.
- Adapter guide: "Delivery guarantees" and "Reconnect" rewritten for both modes; `Ack`
  documented; proto comments; CHANGELOG `[0.1.0]`.

## 9. Tests

- Unit: `next_resend_at` defaulting picks up a never-sent row; `enqueue` `NoConversation` versus
  database-error handling.
- Unit: proto round-trip and old-decoder compatibility for `Features.acks` and `Ack.error`;
  registry routing for `acks` vs non-`acks` sessions, mixed sessions, live-vs-redelivery dedupe,
  resend bypass; Ack sanitisation; backoff clamp.
- Store integration (pg): enqueue idempotent and refused for a missing or erased conversation;
  order; ack deletes; fail/expire null the frame; scoping by instance; due resends; expiry;
  prune; erase_core and principal erase delete rows; `acks` flag round trip.
- Coordinator integration (in-process + pg): end stored while disconnected and delivered on
  attach; delivered after a simulated restart (a new registry and coordinator over the same
  database, flag cache loaded from the database); ack stops resends; `Ack.error` stops resends
  and audits once with the code only; a non-`acks` session's `Ack` causes no database write;
  existing non-`acks` tests pass untouched; true→false flip expires rows; queued Start only
  after the key is recorded; graceful half-close waits for in-flight inbound admission.
- e2e (cluster, `--test-threads=1` for this file): channel-http with `acks`; create a
  schedule that fires while channel-http is scaled to 0; poll `channel_outbound` until the row
  exists; `kubectl rollout restart` the coordinator deployment only (never the namespace); scale
  channel-http back; poll until the row is deleted (acked); assert the end text is in
  `GET /v1/conversations/{ref}/inbox`. A second case drives the failure path if fake-llm can
  delay a reply (check for a delay directive): the client closes the HTTP request mid-turn and
  the test asserts `state = 'failed'`, `failure_code = 'recipient_gone'` and one audit row; if
  fake-llm cannot delay, the failure path is covered at integration level only and the e2e
  file says so. The existing irc
  suite (non-`acks`) passes unchanged.
