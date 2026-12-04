# v2 runtime visibility

Status: approved r2 (auto-develop; coherent at round 2, r2 notes applied). Cycle 1 of the 2026-11-29 architectural-review
programme (integration branch `programme/arch-review`).

## 1. Request

User, verbatim: "Deliver all the architectural fixes using auto-develop, then fix all the docs, then sequentially fix the
partial and absent status scenarios". This cycle addresses the review findings: "The DB pool is hard-coded at 10
connections ... with no pool metric. `/healthz` is a static "ok" used for both liveness and readiness. Metrics cover a few
feature counters only: no turn latency, LLM errors, queue depth or outbox backlog. The broker has no metrics at all." and
"Background work is about 18 independent timer loops with no shared supervisor or registry ... no backlog or last-success
visibility."

Constraints: the existing opt-in metrics model (`docs/specs/2026-11-23-v2-metrics-endpoint.md`), least privilege,
content-free metrics, YAGNI, single-replica coordinator, every operator env var documented in `docs/INSTALL.md`.

## 2. Decision log

| # | Question | Chosen | Why | Conf. |
|---|---|---|---|---|
| V1 | DB pool size | `KUBECLAW_DB_MAX_CONNECTIONS`, default 10, range 2-100, invalid is a startup error | Unchanged default; operators can raise it | high |
| V2 | Pool visibility | Gauges read at render time from the pool handle, no query: `kubeclaw_db_pool_max_connections`, `kubeclaw_db_pool_connections`, `kubeclaw_db_pool_idle_connections`, `kubeclaw_db_pool_in_use_connections` (size minus idle). No acquire-wait metric (deferred). | in_use against max shows saturation | high |
| V3 | Readiness | A background readiness checker (a registered loop) pings `SELECT 1` every 3 s with a 1 s timeout over a dedicated second pool of max 1 connection (lazy, `acquire_timeout` 1 s). State starts unready, becomes ready on the first success, becomes unready after 3 consecutive failures, and is also unready when the last completed check is older than 3 intervals (a dead checker cannot hold the pod ready). `GET /readyz` on the blob listener 9001 (same listener and TLS scheme as `/healthz`, outside the timeout and concurrency layers) reads only that state: 200 `ok` or 503 `database unavailable`. The readinessProbe moves to `/readyz`; startup and liveness stay on `/healthz`. Behaviour change, documented: with the database unreachable (or out of connection slots for the dedicated connection) for about 18 s the pod leaves the Service endpoints, so new connections to 9000-9003 are refused while open gRPC streams stay open. | Only database loss, never load on the main pool, makes the pod unready | medium |
| V4 | Liveness | Static `/healthz` | A restart cannot fix a lost database and would kill in-flight turns | high |
| V5 | Background loops | Module `supervise`: a process-global loop registry. `spawn_loop(name, future)` registers the loop and marks it running; a `LoopHandle::pass(PassResult)` call per pass (`ok`, `failed`, `panicked`). Families `kubeclaw_loop_passes_total{loop,result}`, `kubeclaw_loop_last_success_timestamp_seconds{loop}`, `kubeclaw_loop_running{loop}`. A loop task that ends outside shutdown logs an error and sets running to 0. No automatic restart. Every existing loop adopts it; an integration test asserts the full list of loop names on `/metrics`. | Loops already isolate panics per pass; the gap is visibility | high |
| V6 | Turn and LLM metrics | `kubeclaw_turns_total{kind,outcome}` and histogram `kubeclaw_turn_seconds` (buckets 0.5, 1, 2, 5, 10, 30, 60, 120, 300, 600) recorded by a drop guard at the turn entry so every exit path counts. `kubeclaw_llm_requests_total{outcome}` with outcome one of `ok`, `http_4xx`, `http_429`, `http_5xx`, `timeout`, `transport`, `cancelled` (the request was dropped before it ended: turn cancellation or the turn deadline), and histogram `kubeclaw_llm_request_seconds`, recorded around the LLM client call. Gauges from a new `TurnControl::counts()`: `kubeclaw_turn_queue_depth` (queued, not running, summed over all keys) and `kubeclaw_turns_in_flight` (running). `kind` and `outcome` are closed enums in code. | Latency needs buckets for alerting | medium |
| V7 | Outbox backlog | A 15 s sampler loop (registered) calls a new `backlog()` in each store outbox module, each with that table's own undelivered predicate, and sets `kubeclaw_outbox_backlog{outbox}` (undelivered and not given up; leased rows count), `kubeclaw_outbox_oldest_age_seconds{outbox}`, and `kubeclaw_outbox_gave_up{outbox}` for tables with a give-up state. Scrape never touches the database. Docs list which outboxes have no give-up gauge. | Cheap scrapes; dead letters visible | medium |
| V8 | Broker metrics | Opt-in `KUBECLAW_BROKER_METRICS_BIND`: own plain-HTTP listener serving only `GET /metrics` (405 other methods, 404 other paths). Families `kubeclaw_broker_requests_total{entry,outcome}`, `kubeclaw_broker_tunnels_active`, `kubeclaw_broker_token_rejections_total{reason}`, `kubeclaw_broker_dns_denied_total`. Broker `/healthz` stays static. | Mirrors the coordinator's model | medium |
| V9 | Plumbing | New dependency-free workspace crate `crates/metrics` (`kubeclaw-metrics`): `Counter`, `CounterVec`, `Gauge`, `GaugeVec`, `Histogram`, atomics (label maps behind a short mutex), exposition-format escaping, render helpers. New families use it; existing hand-rendered families stay (migration deferred). The family-list test asserts no duplicate family names. | Two binaries need the same primitives; the broker cannot depend on the coordinator | medium |
| V10 | Deploy | `deploy/components/metrics` gains the broker env (`0.0.0.0:9005`), a `metrics` containerPort and a separate additive NetworkPolicy `broker-metrics-ingress` with one peer carrying both `kubeclaw.io/metrics-scraper: "true"` selectors, port 9005 only. The readiness probe change is in `deploy/base`. | Opt-in, least privilege | high |
| V11 | Labels | Fixed words, operator-named catalog entry names, static loop and outbox names. No user, conversation, principal or content. | Bounded, content-free | high |
| V12 | Deferred | JSON logs, tracing, alert rules, acquire-wait metrics, migrating the older families | Not in the finding | high |
| V13 | State | Metrics are process-global statics. The pool handle for the gauges is a `OnceLock` set at startup (a second `set` is ignored; gauges render nothing when unset). Readiness state is an `Arc` passed to the router; the check interval is injectable for tests. | Matches the existing pattern | high |

## 3. Testing

- Unit: metric primitives and escaping; config parsing; registry; readiness state machine (start unready, 1 success, 3
  failures, staleness).
- Integration: `/readyz` 200, then 503 once the dedicated pool's target is gone, and still 200 while the main pool is
  saturated; `/metrics` shows the turn, LLM, pool, loop and outbox families after a fake-LLM turn; the full loop-name
  list; the broker listener's method and path semantics.
- e2e: `runtime_visibility.rs` (shard 1): after a turn the coordinator `/metrics` has the turn and LLM families and loop
  last-success timestamps; broker `/metrics` answers a labelled scraper pod and not an unlabelled one. Render tests: the
  readiness probe path is `/readyz`; the component's broker policy has a single two-selector peer.

## 4. Round notes

Round 1 (not coherent): readiness pinged through the shared pool (could remove the singleton from endpoints under load);
V2 contradicted itself; queue depth undefined; outbox predicates differ per table and dead letters were invisible; the
registry could drift. Round 2 (coherent): dedicated connection and threshold, definitions fixed, per-module `backlog()`,
behavioural loop-list test; notes applied: staleness, initial state, connection-slot note, injectable interval, closed
label enums, tolerant `OnceLock`.

## 5. Implementation notes

- `cancelled` was added to the LLM outcome words after code review: a hung model call killed by the turn deadline or a cancel was otherwise invisible. It is recorded (count and duration) when the pending `complete` future or the metered stream is dropped unfinished.
- Broker outcome words: `ok`, `unauthenticated`, `denied`, `not_found`, `upstream_error`, `bad_request`, `error`; `entry` is a catalog id, `dynamic` or `none`.
- Turn outcomes: `completed`, `refused`, `failed`, `cancelled`, `timed_out`, `aborted`.
- Migration `0089` was added for the give-up counts (an index on the outbox give-up state).
