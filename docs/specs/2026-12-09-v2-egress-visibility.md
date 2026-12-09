# V2 egress visibility: surfacing failed outbound network attempts

**Status:** approved 2026-12-09. The design went through an autonomous design log and three coherence-review rounds; one fork was decided earlier by the user. Build on `programme/tool-exec`; no merge to `main`, no push.

**Request:** "Is there anywhere that failed network attempts are logged to, and is there any way to surface that to a user?", then "I'd like all three", meaning:
1. Broker refusals go into a store that operators can query, and they show next to the tool call.
2. A failed tool call is tagged with the egress reason, for the UI and the model.
3. Cilium Hubble drop events for KubeClaw workload pods are ingested (optional).

## 1. Problem
Today:
- **Broker refusals** reach only the broker's stderr (`kubeclaw-broker: audit principal= entry= dest= decision=`) and its Prometheus counters. The reason vocabularies differ across paths, and nothing ties a refusal to a turn or tool call.
- **NetworkPolicy drops** are recorded nowhere by KubeClaw.
- **A user** sees only the tool's own error text, for example `tcp connect error: deadline has elapsed`.

## 2. Decisions

### Broker events (cycle E1)
| # | Decision |
|---|---|
| V1 | **Reason enum:** one closed set for every broker refusal or failure site: `not_admitted`, `invalid_token`, `no_credential`, `deny_list`, `dns_failed`, `redirect_refused`, `cap_reached`, `dial_failed`, `upstream_error`, `tls_failed`, `not_ipv4`.<ul><li>Every stderr audit line gains `reason=<enum or ->` and `workload=<token workload claim>`. This is a deliberate change to the log-line contract, and the existing line tests change in the same cycle.</li><li>A table-driven test maps every refusal site to an enum value.</li><li>Allowed requests stay stderr-only.</li></ul> |
| V2 | **Reporter:** the broker queues each denied or failed attempt as an event `{entry, dest, reason, workload, principal (token sub), turn (token tid, if any), at}`.<ul><li>The queue is bounded and async, drops the oldest event when full, and counts drops in `kubeclaw_broker_egress_events_dropped_total`.</li><li>It flushes on the first event, and at most every 200 ms after that.</li><li>It never delays a proxied request.</li><li>It POSTs batches to the coordinator gateway at `POST /v1/egress-events`.</li></ul> |
| V3 | **Auth:** a new token type `egress-report` with audience `coordinator`. The broker mints one from its keyring at most every 60 s, with a 120 s TTL.<ul><li>`verify_delegation` rejects it.</li><li>The new verifier rejects `delegation`, `broker`, `identity`, `tunnel` and `secret-admin` tokens.</li><li>Both directions are tested.</li><li>As defence in depth, the route refuses requests that arrive through the broker's `kubeclaw-gateway` passthrough route.</li></ul> |
| V4 | **Route limits:**<ul><li>A pre-auth permit, plus a new dedicated route pool `egress` (C4 `permits.rs`: 8 in flight by default).</li><li>Body capped at 64 KiB, with the duplicate-key check.</li><li>At most 100 items per batch.</li><li>Field caps: `dest` at most 255 bytes, `entry` at most 128, `workload` at most 128, no control characters.</li><li>`dest` is `host:port` or `ip:port` only, and validated as such. A path or query is never accepted.</li></ul> |
| V5 | **Storage:** table `egress_event` (migration `0109`) with columns `id`, `source` (`broker` or `cni`), `entry`, `dest`, `reason`, `workload`, `principal`, `job_id`, `turn_id`, `call_id`, `tool`, `task_id`, `agent_run_id`, `count`, `first_seen` and `last_seen`.<ul><li>Rows are aggregated with an upsert on (`source`, attribution key, `entry`, `dest`, `reason`). The attribution key is the `job_id`, else the turn, else the principal, else `unattributed`.</li><li>**Attributed events:** at most 50 distinct (`dest`, `reason`) rows per job or turn. Beyond that, the count goes to one fold row with `dest = '*'` and `reason = 'other'`. There is also an ingest rate limit per principal.</li><li>**Unattributed events:** a global cap of 10,000 distinct rows, with one fold row beyond it, and a global ingest rate limit per source.</li></ul> |
| V6 | **Correlation:**<ul><li>The turn pre-sets `ToolInvocation.job_id` to a fresh uuid. Before the Job is created, it commits a row in `egress_workload` (`job_id` unique, `principal`, `turn_id`, `call_id`, `tool`, `task_id`, `agent_run_id`, `created_at`).</li><li>A background task registers its task id in the same way, because the task id is its token's `workload`.</li><li>Ingest joins `workload` to this table. An event that has no mapping yet is stored without attribution.</li><li>When the mapping appears, the attribution columns are backfilled idempotently, without overwriting columns that are already set.</li><li>Capability per-call tokens carry `tid`, so their events are attributed to the turn. Catalog tokens minted by the coordinator are attributed to the principal only.</li></ul> |
| V7 | **Access and retention:**<ul><li>`GET /admin/egress-events` is admin RBAC only (`admin:audit`). It filters by `user`, `turn`, `tool`, `reason`, `source` and `since`, with a keyset cursor and a `limit`.</li><li>Unattributed rows are admin-only.</li><li>Both tables are swept after 30 days (`KUBECLAW_EGRESS_EVENT_RETENTION_DAYS`). `egress_workload` is kept at least as long as `egress_event`.</li><li>Principal erase deletes both tables' rows for that principal. A test covers an event that is backfilled after the erase was queued.</li></ul> |

### Tagging the tool call (cycle E2)
| # | Decision |
|---|---|
| V8 | **The tag:** when a tool call fails, `tool.finished` gains an optional `egress_denied` field: `{count, items[≤5]{dest, reason, source}}`. It is absent otherwise.<ul><li>**Grace query:** wait at most `KUBECLAW_EGRESS_TAG_GRACE_MS` (default 1500). The wait applies only when the Job's tool declares egress (credentials or services) or its `egress_workload` row already has events. A timed-out Job gets one query and no wait.</li><li>Waits are measured by the metric `kubeclaw_egress_tag_wait_seconds`.</li><li>The tag is best effort; the admin API is the source of truth.</li></ul> |
| V9 | **Model note:** append a fixed note to a failed tool result: `[network: outbound connections were refused (<reason phrases>)]`.<ul><li>The reason phrases come only from a fixed map of the reason enum.</li><li>The note contains no destination, count or other text taken from the event.</li></ul> |
| V10 | **Visibility:**<ul><li>Activity already limits a user to their own turns. The tag items carry the destination and the reason, but never a principal.</li><li>kc-approval-ui renders `dest` as truncated text.</li><li>Channel adapters receive the reason enums only, never destinations.</li></ul> |

### Hubble ingestion (cycle E3)
| # | Decision |
|---|---|
| V11 | **Component:** an optional component `deploy/components/hubble-egress`, off by default.<ul><li>DaemonSet `kubeclaw-flow-reader`, a new crate and binary.</li><li>It reads `/var/run/cilium/hubble.sock` through a read-only hostPath, using vendored Hubble `observer` and `flow` protos and a tonic Unix-socket client (prototyped first).</li><li>It keeps DROPPED and policy-denied EGRESS flows whose source pod is in the KubeClaw namespace.</li><li>It reads `kubeclaw.io/job-id`, or the capability label, from the pod object. Unlabelled pods are recorded without attribution, never guessed.</li><li>It aggregates per (pod, `ip:port`) per 10 s, caps posts per node per window, and POSTs with `source: cni` to the same route.</li></ul> |
| V12 | **Placement and hardening:**<ul><li>It runs in its own namespace with PSA `privileged`, applied by a cluster admin as an admin-bootstrap step, never through the deployer. Least-privilege and single-namespace modes don't support it, and enabling it there fails the install.</li><li>Pod settings: `readOnlyRootFilesystem`, drop ALL capabilities, seccomp `RuntimeDefault`, no host network, root or the socket's group.</li><li>The coordinator NetworkPolicy gains an ingress peer with a namespace selector on 9003.</li><li>Relay mode is not built. e2e proves the component on Cilium only.</li></ul> |
| V13 | **Reader auth:** TokenReview of the reader's projected ServiceAccount token, reusing the exchange code in `gateway/exchange.rs`. It has its own reader-identity mapping (`KUBECLAW_FLOW_READER_SERVICE_ACCOUNT=<ns>/<sa>`), so a capability's ServiceAccount cannot post CNI events. |
| V14 | **Pod labels:** tool and sandbox pods carry `kubeclaw.io/job-id`. |

## 3. Not built
- Recording allowed traffic.
- A live `egress.*` activity event kind.
- Hubble relay or TLS mode.
- Calico or other CNIs.
- Per-connection audit for operator egress-profile pods, except through E3 drops.

## 4. Testing
Each cycle adds unit and integration tests and e2e on `kubeclaw-e2e-2` (fixture-less):
- **E1:** a tool refused by the broker shows up in `GET /admin/egress-events`, attributed to its turn and tool.
- **E2:** the same failure's `tool.finished` carries `egress_denied`, and the model sees the fixed note.
- **E3:** an unprofiled tool's direct connection (as in `tool_direct_egress.rs`) produces a `cni` event and a tag.

## 5. As built
- [x] E1 (branch `egress/e1-broker-events`; tasks 1-3: broker reasons, reporter and `egress-report` token; ingest, tables and job registration; admin route, sweep, erase and docs). As built, with the deviations from V1 to V7:
  - **Scope column.** `egress_event` has a `scope` column (the attribution key) that V5 does not list, and the upsert key is (`source`, `scope`, `entry`, `dest`, `reason`). Scopes: `job:<id>`, `workload:<id>`, `turn:<id>`, `principal:<id>`, `unattributed`. Fold rows have `entry` `*`, `dest` `*`, `reason` `other` (V5 gave only `dest` and `reason`).
  - **`workload:<uuid>` scope.** An event that names a UUID workload with no `egress_workload` row yet is stored under `workload:<id>` (V6 said "without attribution"), counted against the 10000 unattributed budget; two such workloads never merge. Only UUID workloads get this scope; `capability:<name>` workloads can never be registered, so their events keep V6's turn attribution (a capability's per-call token carries the turn) and are not parked under a workload scope.
  - **Ingest-side backfill.** V6 had the registration backfill the rows; as built, `register_workload` is one `INSERT ... ON CONFLICT DO NOTHING` and the backfill runs in the first later ingest that names the workload (rows move under `job:<id>` in chunks of 500, merging counts and applying the job's 50-row cap). If no later event arrives the rows stay under `workload:<id>` until the sweep. The registered mapping wins over the event's own user and turn.
  - **Warm sandboxes** are not registered, so their events carry no job (turn, user or unattributed); a **background** tool's rows have no `call_id` (the id is its task's); `redirect_refused` is in the enum but reserved (the broker returns a 3xx unfollowed, no site emits it); refusals the broker never audits (404 for an unknown entry, a path-traversal 400, the `/verify` route, plain-HTTP Tunnel or Verify entries) are not reported.
  - **Locking.** Every `egress_event` write takes one advisory lock with a 2 s `lock_timeout`; a timeout is `503 egress_busy` with `Retry-After: 1`, which the broker retries. Ingest also returns 503 while a principal erase holds the lock (the erase holds it to its commit and waits for it at most 10 s). Rate limits and pools are per replica.
  - **Backfill keeps ids.** Rows stored under `workload:<id>` are re-scoped in place (id kept) when the job's key does not exist; only a key collision merges into the existing row and deletes the source, and a row over the job's cap is folded. `GET /admin/egress-events` is a by-id walk, not a snapshot (ADMIN-API).
  - **Erase order and registration.** `ingest` resolves the mapping, checks the user (`erased_at`) and only then backfills, so rows parked for an erased user's job are never moved under it; `register_workload` reads the user row `FOR SHARE` and registers nothing for an erased user. Dropped events are counted (`kubeclaw_egress_events_dropped_total{reason="erased"}`, `dropped` in the response; `accepted` excludes them).
  - **Workload retention.** An `egress_workload` row is swept only when it is older than the window and no `egress_event` names it (`job_id` or `workload`), so it outlives the events it attributes. Migration `0109` gains partial indexes on `egress_event (job_id)` and `(workload)` for that check.
  - **New error code** `invalid_reason` (400) on the admin route.
  - **Admin route (V7).** `GET /admin/egress-events` returns the user under the key `user` (a user reference), not `principal`: API convention 8 removed that key name. The `user` filter takes a user id or a username. `since` compares `last_seen`. Unattributed rows (`unattributed`, `workload:*`) are returned to the same admin grant; there is no other view. CLI: `kubeclaw-admin egress-events list`.
  - **Retention and erase (V7).** Two classes in the retention loop, `egress_event` (by `last_seen`) and `egress_workload` (by creation), one setting (`KUBECLAW_EGRESS_EVENT_RETENTION_DAYS`, default 30, `0` keeps). Principal erase deletes both tables' rows for the user under the ingest lock, and `ingest` drops any later event whose user (the token's or the registered job's) has `erased_at` set, so an event backfilled after the erase never lands under the erased user (the same tombstone rule the erase uses for other late writes).
  - **E2E (task 4).** `e2e/tests/egress_events.rs`: a tool's non-admitted broker request is listed by `GET /admin/egress-events` with scope `job:<id>`, `call_id`, tool and reason; the broker stderr line carries `reason=` and `workload=`.
- [ ] E2
  - **E2 (tasks 1-5).**
    - **Store.** `denied_for_job` returns count (sum over every row, fold included), a `fold` flag and at most 5 non-fold items, read in one REPEATABLE READ transaction.
    - **Lookup.** `turn::egress_tag::{lookup, note, reasons, append_note}`. It queries at once, then polls every 100 ms until rows appear or `KUBECLAW_EGRESS_TAG_GRACE_MS` (default 1500, `0..=10000`) has elapsed. Every query has a 2 s timeout, so a lookup takes at most grace + 2 s. A store error or timeout means no tag and a warn log. Metric `kubeclaw_egress_tag_wait_seconds`.
    - **Wiring.** `DispatchResult` and `Executed` carry `job_id` and `declares_egress`, set by the registry and sandbox Job paths only. `post_call` looks up after `normalize_tool_content` and before the tap, so the detail, the channel text and the stored row share the noted text. The note goes on its own line (a newline only when the text is non-empty and does not end with one).
    - **Deviation from V8 (wait rule).** The wait applies when `declares_egress && code != ToolTimedOut`. V8 also says "or its `egress_workload` row already has events"; that is equivalent in effect, because the immediate first query returns existing events and a timed-out Job still gets that one query.
    - **Activity.** `EventBody::ToolFinished.egress_denied` reuses the store's `DeniedSummary` and survives detail stripping. Projection: `{count, items: [{reason, source}]}` at Status and `{count, items: [{dest, reason, source}]}` at Detail.
    - **Deviation from V10 (dest is Detail only).** V10's premise, "Activity already limits a user to their own turns", is false for roster members and delegates, who read at Status. `dest` derives from the model-chosen arguments, which are detail-only elsewhere, so it is withheld at Status.
    - **Channels.** `ToolActivityEvent.egress_denied_reasons` (proto field 12, additive): distinct reason enums on a failed FINISHED at both levels, never a destination.
    - **UI.** kc-approval-ui renders the tag (task 4 of the cycle).
    - **Background tasks.** A failed task's stored result gets the note only (one query, no wait; there is no `tool.finished`). It may miss the events of a task that failed within the broker's flush window (about 200 ms).
    - **Untagged.** Warm sandbox calls, capability calls and nested gateway calls (no Job id).
    - **E2E (task 5).** `e2e/tests/egress_events.rs` checks the tag and the persisted note; it reads the turn view as admin at Status level, so it asserts `dest` is absent there.
- [ ] E3
