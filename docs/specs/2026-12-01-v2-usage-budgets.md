# v2 usage accounting and budgets

Status: approved r2 (auto-develop; coherent at round 2). Phase 3 scenario 2 of the 2026-11-29 architectural-review programme
(integration branch `programme/arch-review`). Branch `feat/usage-budgets`.

## 1. Request

User, verbatim: "Deliver all the architectural fixes using auto-develop, then fix all the docs, then sequentially fix the partial and
absent status scenarios". Scenario: "Team token and cost accounting, budgets" (`docs/scenario-gaps.md`, partial): "Quotas count calls,
not tokens or cost ... Per-principal token or cost accounting is absent: the only token metric is `kubeclaw_agent_tokens_total{direction}`
... ordinary turns have none."

Constraints: no outward-facing action; the store crate owns all SQL; the central admin route table (`admin/access.rs`) owns authz; the
docs tests keep ADMIN-API, INSTALL and the env reference in sync; YAGNI; the scenario moves from partial to present.

## 2. Decision table (effective set)

The naming rule: "usage budget" (bare "budget" already means hook `budget_secs`, the thinking budget and the gateway's nested-call budget).

| # | Decision |
|---|---|
| D1 | Scope: accounting, enforced usage budgets, reporting. No invoices or chargeback export. |
| D2 | Capture in the coordinator at its model-call sites (the broker only proxies and never parses usage). |
| D3 | Record uncached input, cache creation, cache read and output tokens separately; `StreamEvent::Usage` gains the split and keeps its summed `input_tokens` for current consumers. |
| D4 | Per-call ledger `llm_usage` plus daily rollup `llm_usage_daily`, written in one transaction. |
| D5' | Ledger `principal UUID NOT NULL` with no FK (a ledger row outlives an erased or deleted principal; retention bounds it); `channel_instance_id` and `conversation_id` no FK (a row outlives a deleted conversation or channel); `turn_id`, `agent_run_id` plain nullable ids. |
| D6' | Rollup key `(day, principal, channel_key, model, source)`, `channel_key` = channel instance id or `''`; no FK. One store function `record`: ledger INSERT and rollup `ON CONFLICT DO UPDATE SET col = llm_usage_daily.col + EXCLUDED.col` in one transaction. |
| D7' | Prices from `KUBECLAW_MODEL_PRICES`, parsed strictly at startup; cost computed at write time and stored. Prices are keyed by the model id actually sent upstream: `deps.model` (turns, compaction), `profile.model` or `deps.model` (subagents), the request body's `model` (gateway). |
| D8' | Unpriced model: cost NULL, counted in `unpriced_calls`. Point-in-time guard on `PUT` of a `cost_usd` budget (section 6.3); startup WARN; WARN on agent profile create/update (no refusal there); `unpriced_calls` beside `spent`. |
| D9 | Budget subjects: user, group, channel instance. |
| D10 | Metric `tokens` or `cost_usd`; period `day` or `month` (UTC calendar). |
| D11' | Budget `tokens` = `input_tokens` (uncached) + `cache_creation_tokens` + `output_tokens`, derived, never `cache_read_tokens`. Reports show `tokens` and `cache_read_tokens` separately. |
| D12' | Enforced before every model call: turn loop, subagent loop, gateway messages, chat, embeddings. Compaction is never refused, always recorded. One store query, no cache; a changed budget applies from the next model call. |
| D13 | No reservations; in-flight calls may overshoot (D29). |
| D14 | Every applicable budget must have room; the first exhausted one is reported. |
| D15 | All principals are recorded, `svc:<cap>` service principals and anonymous included. Which budgets apply is D27. |
| D16' | Refusal texts in section 7. Gateway: HTTP 429 `rate_limit_error` with `Retry-After`. Turn: rendered verbatim. Subagent: run ends `failed` with that reason. |
| D17' | One resource `admin:usage`: reads `Access::read`, writes `Access::admin`; routes in section 8. |
| D18' | CLI `kubeclaw-admin usage report\|calls` and `usage budget set\|list\|show\|remove`. |
| D19' | No self-service tool this cycle (follow-up); the refusal text says why and when it resets. |
| D20 | Metrics without a principal label (section 10); `kubeclaw_agent_tokens_total` stays. |
| D21' | Ledger write failure: log, `kubeclaw_usage_write_failures_total`, the call continues. Budget-read failure: fail open (turns and gateway alike; no 5xx because of it), log, `kubeclaw_budget_check_failures_total`. |
| D22' | No usage block (including a gateway stream the client dropped before the final usage event, and upstream errors): no row, `kubeclaw_llm_usage_unmeasured_total{source}`. One record per call, at its end; later `Usage` events replace earlier ones. |
| D23' | `KUBECLAW_RETENTION_USAGE_DAYS` (ledger, default 90, `1..=3650`) and `KUBECLAW_RETENTION_USAGE_DAILY_DAYS` (rollup, default 400; at least the longest month: minimum 32, below is a startup error). |
| D24' | `principal_erase` deletes the principal's ledger rows, rollup rows and user budgets in its transaction; `PrincipalEraseCounts.usage_rows_removed`. Group totals shrink accordingly. Deleting a group or channel instance removes its budgets by FK cascade. |
| D25 | Quotas unchanged. |
| D26' | Three test levels (section 12). |
| D27 | Applicable budgets: user budgets of the principal; budgets of every group the principal currently belongs to; channel-instance budgets only when the call has a channel instance (a turn, a subagent run, or a gateway call whose delegation carries `channel_instance`), otherwise only user and group budgets. Group spend = summed spend of the group's current members in the period (membership changes move a member's period history in or out). `svc:<cap>` principals are `user` rows in no group. The anonymous principal is a `user` row named `anonymous` (migration 0010), so a user budget on `anonymous` caps all anonymous use; it is in no group, and channel budgets apply as usual. (Corrected during T1: the r2 log assumed it had no row.) |
| D28 | `usage_budget` table (section 4). |
| D29 | Overshoot: a budget can be exceeded by at most one model call per concurrent in-flight model call (turns, subagent runs, gateway requests). |

Review notes settled here: (1) the D8' guard is point-in-time (6.3); (2) channel scope in D27; (3) the rollup has no FK to
`channel_instance`, so a channel instance re-created under the same id inherits the old period's spend until retention clears it
(accepted, documented); (4) column definitions in section 4; (5) fail-open covers the gateway (residual risks); (6) subject path formats in
8.1; (7) retention floor in D23'; (8) overshoot wording in D29.

## 3. Facts the design rests on (verified in the tree)

- `StreamEvent::Usage { input_tokens: u32 (uncached + cache creation + cache read), output_tokens: Option<u32> }`
  (`crates/coordinator/src/llm/mod.rs`); the split is decoded and summed in `llm/anthropic.rs` (`decode_sse_event`, `decode_sse_events`).
  The e2e fake LLM (`reference/fake-llm/src/lib.rs`) emits `usage.input_tokens` in `message_start` and `output_tokens: 1` in `message_delta`
  (and `prompt_tokens`/`completion_tokens` on chat, 3 tokens per input on embeddings): it is enough for the e2e test with no change
  (no cache fields: zero).
- Call sites: `turn/body.rs::consume_model_stream` (turn loop; `deps.model`), `turn/agent/run.rs` (subagent collector, `usage.set`),
  `turn/mod.rs` compaction summarize (`complete_metered`, usage dropped today), gateway `operation.rs` (`Op::usage_from_body`,
  `Op::scan_sse_block`, `Op::log_completed`; usage is "for the log line only" today) with `messages.rs`, `chat.rs`, `embeddings.rs`.
- The gateway already has `Reason::BudgetExceeded` (wire text `nested_budget_exceeded: ...`) for the nested-call budget. The new reason is
  a separate variant `UsageBudgetExceeded` with the prefix `usage_budget_exceeded:`.
- `KUBECLAW_GATEWAY_ALLOWED_MODELS` is the messages list (default: `KUBECLAW_MODEL`); `KUBECLAW_GATEWAY_CHAT_MODELS` and
  `KUBECLAW_GATEWAY_EMBEDDINGS_MODELS` are the others. An agent profile's `model` must be the main model or on the messages list.
- Retention (`crates/coordinator/src/retention.rs`) has classes `audit, lifecycle_outbox, task_event_outbox, task_result, agent_run, turn,
  blob`; this cycle adds `usage` and `usage_daily`.
- Quota admin routes live in `admin/quota_routes.rs`, registered in `admin/mod.rs` with `Access::admin("admin:quota")`.
  Latest migration: 0091.

## 4. Data model (migration `0092_usage.sql`)

```sql
CREATE TABLE llm_usage (
    id                    BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    created_at            TIMESTAMPTZ NOT NULL DEFAULT now(),
    principal             UUID        NOT NULL,                 -- no FK: a ledger row outlives its principal
    channel_instance_id   TEXT        NULL,                     -- no FK
    conversation_id       UUID        NULL,                     -- no FK
    turn_id               UUID        NULL,
    agent_run_id          UUID        NULL,
    source                TEXT        NOT NULL CHECK (source IN ('turn','agent','compaction','gateway')),
    via                   TEXT        NULL,                     -- gateway: calling capability name
    model                 TEXT        NOT NULL,
    input_tokens          BIGINT      NOT NULL CHECK (input_tokens >= 0),          -- UNCACHED input
    cache_creation_tokens BIGINT      NOT NULL CHECK (cache_creation_tokens >= 0),
    cache_read_tokens     BIGINT      NOT NULL CHECK (cache_read_tokens >= 0),
    output_tokens         BIGINT      NOT NULL CHECK (output_tokens >= 0),
    cost_microusd         BIGINT      NULL CHECK (cost_microusd >= 0)             -- NULL = unpriced
);
CREATE INDEX llm_usage_created ON llm_usage (created_at, id);               -- retention, calls report window
CREATE INDEX llm_usage_principal_created ON llm_usage (principal, created_at DESC, id DESC);  -- calls report by user

CREATE TABLE llm_usage_daily (
    day                   DATE   NOT NULL,                       -- UTC
    principal             UUID   NOT NULL,
    channel_key           TEXT   NOT NULL,                       -- channel instance id, '' when none
    model                 TEXT   NOT NULL,
    source                TEXT   NOT NULL CHECK (source IN ('turn','agent','compaction','gateway')),
    calls                 BIGINT NOT NULL DEFAULT 0,
    unpriced_calls        BIGINT NOT NULL DEFAULT 0,
    input_tokens          BIGINT NOT NULL DEFAULT 0,             -- UNCACHED input
    cache_creation_tokens BIGINT NOT NULL DEFAULT 0,
    cache_read_tokens     BIGINT NOT NULL DEFAULT 0,
    output_tokens         BIGINT NOT NULL DEFAULT 0,
    cost_microusd         BIGINT NOT NULL DEFAULT 0,             -- sum over priced calls only
    PRIMARY KEY (day, principal, channel_key, model, source)     -- also serves retention (day-first)
);
CREATE INDEX llm_usage_daily_principal_day ON llm_usage_daily (principal, day);           -- budget check: user and group members
CREATE INDEX llm_usage_daily_channel_day ON llm_usage_daily (channel_key, day) WHERE channel_key <> '';  -- budget check: channel

CREATE TABLE usage_budget (
    id                  UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    subject_kind        TEXT NOT NULL CHECK (subject_kind IN ('user','group','channel_instance')),
    user_id             UUID NULL REFERENCES "user" (id) ON DELETE CASCADE,
    group_id            UUID NULL REFERENCES "group" (id) ON DELETE CASCADE,
    channel_instance_id TEXT NULL REFERENCES channel_instance (id) ON DELETE CASCADE,
    metric              TEXT NOT NULL CHECK (metric IN ('tokens','cost_usd')),
    period              TEXT NOT NULL CHECK (period IN ('day','month')),
    limit_value         BIGINT NOT NULL CHECK (limit_value > 0),  -- tokens, or micro-USD
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT usage_budget_one_subject CHECK (
        (subject_kind = 'user'             AND user_id IS NOT NULL AND group_id IS NULL AND channel_instance_id IS NULL) OR
        (subject_kind = 'group'            AND group_id IS NOT NULL AND user_id IS NULL AND channel_instance_id IS NULL) OR
        (subject_kind = 'channel_instance' AND channel_instance_id IS NOT NULL AND user_id IS NULL AND group_id IS NULL))
);
CREATE UNIQUE INDEX usage_budget_user_uq    ON usage_budget (user_id, metric, period) WHERE user_id IS NOT NULL;
CREATE UNIQUE INDEX usage_budget_group_uq   ON usage_budget (group_id, metric, period) WHERE group_id IS NOT NULL;
CREATE UNIQUE INDEX usage_budget_channel_uq ON usage_budget (channel_instance_id, metric, period) WHERE channel_instance_id IS NOT NULL;
```

The `tokens` figure everywhere (budget check, reports, metrics label `class` excepted) is `input_tokens + cache_creation_tokens +
output_tokens`; `cache_read_tokens` is reported as its own column. Cost is micro-USD (`1` = `0.000001` USD).

## 5. Capture

### 5.1 The `Usage` split and prices

`StreamEvent::Usage` gains `uncached_input_tokens`, `cache_creation_tokens`, `cache_read_tokens` (all `u32`); `input_tokens` stays the sum
(context-window consumers unchanged). `decode_sse_event` builds all four; `DecodeState` carries the split to the `message_delta`
`Usage`. Existing constructors in tests and `llm/fake.rs` are updated; a fake that sets only `input_tokens` is a helper that puts it all
in `uncached_input_tokens`.

`KUBECLAW_MODEL_PRICES`: `;`-separated entries `<model>=<input>,<output>,<cache_write>,<cache_read>`, USD per million tokens, decimals
`>= 0` with up to 6 fractional digits (exactly four numbers). Example:
`KUBECLAW_MODEL_PRICES="claude-sonnet-4-5=3,15,3.75,0.30;claude-haiku-4-5=1,5,1.25,0.10;embed-small=0.02,0,0,0"`. A bad entry, a
duplicate model, a wrong field count, a negative or non-numeric number, or an empty model is a startup error naming the entry; unset or
empty = no prices. Held as integer micro-USD per million tokens; `cost_microusd = round_half_up(sum(tokens_class * price_class) / 1e6)` per
call (i128 math). Prices are keyed by model id alone.

### 5.2 The recorder

`crates/coordinator/src/usage.rs` (new): `UsageContext { principal, channel_instance: Option<String>, conversation_id, turn_id,
agent_run_id, source, via }`, `Measured { model, split }`, `record(deps, ctx, measured)` and `check(deps, principal, channel_instance, now)`.
`record` prices the call, calls the single store function `kubeclaw_store::usage::record(pool, &Row)` (one transaction: ledger INSERT, then
rollup upsert with `day = (created_at AT TIME ZONE 'UTC')::date`), then increments the metrics; on a store error it logs, increments
`kubeclaw_usage_write_failures_total` and returns. A call with no measurable usage (no `Usage` event, or `message_start.usage.input_tokens`
missing) records nothing and increments `kubeclaw_llm_usage_unmeasured_total{source}`. `output_tokens: None` with an input figure counts as
`0` output (the provider did report the call). Concurrent recorders sum correctly because the upsert adds under the row lock.

### 5.3 Call sites

| Call site | Check before | Record | Context |
|---|---|---|---|
| Turn loop: `turn/body.rs::consume_model_stream` caller, before each `deps.llm.complete` | yes | at stream end (Usage events collected into one `Measured`); also on a stream that errors after a usage block | turn principal, `ctx.channel_instance`, conversation, turn id; source `turn` |
| Subagent loop: `turn/agent/run.rs` collector | yes (refusal fails the run) | at stream end | starting turn's principal, channel instance, run id; model `profile.model` or `deps.model`; source `agent` |
| Compaction: `turn/mod.rs` summarize via `complete_metered` | no, never refused | yes | turn context; model `deps.model`; source `compaction` |
| Gateway `/v1/messages`, `/v1/chat/completions`, `/v1/embeddings` (`gateway/{messages,chat,embeddings}.rs`, shared `operation.rs`) | yes, after authentication and model allow-listing, before the upstream request | buffered 2xx: from the body; stream: when the usage chunk is scanned, recorded once when the stream ends (guard `finish`/drop); a stream that ends or is dropped without usage is unmeasured | principal = delegation `sub`; channel instance = delegation `channel_instance` (may be none); `via` = capability name; model = request body model; source `gateway` |

The gateway keeps its log-line usage parsing; `Op::Usage` is widened to carry the split (messages: cache fields from
`message_start.usage`; chat: `prompt_tokens` -> uncached input, `completion_tokens` -> output; embeddings: `prompt_tokens` -> uncached input,
output 0) and an `Op::measured(usage) -> Option<Measured>` hook feeds `usage::record`. Non-2xx upstream responses record nothing.

## 6. Budget check

### 6.1 Query shape

One store function `check_budgets(pool, principal, channel_instance: Option<&str>, now) -> Option<Exhausted>`:

```sql
WITH applicable AS (
  SELECT b.id, b.subject_kind, b.metric, b.period, b.limit_value, b.user_id, b.group_id, b.channel_instance_id,
         CASE b.period WHEN 'day' THEN $3::date ELSE date_trunc('month', $3::date)::date END AS from_day
  FROM usage_budget b
  WHERE b.user_id = $1
     OR b.group_id IN (SELECT group_id FROM group_member WHERE user_id = $1)
     OR ($2::text IS NOT NULL AND b.channel_instance_id = $2)
), spent AS (
  SELECT a.*, (SELECT COALESCE(SUM(CASE a.metric WHEN 'tokens' THEN d.input_tokens + d.cache_creation_tokens + d.output_tokens
                                                   ELSE d.cost_microusd END), 0)
               FROM llm_usage_daily d
               WHERE d.day >= a.from_day AND d.day <= $3::date
                 AND CASE a.subject_kind
                       WHEN 'user'  THEN d.principal = a.user_id
                       WHEN 'group' THEN d.principal IN (SELECT user_id FROM group_member WHERE group_id = a.group_id)
                       ELSE d.channel_key = a.channel_instance_id END) AS spent
  FROM applicable a
)
SELECT ... FROM spent s LEFT JOIN "group" g ON g.id = s.group_id LEFT JOIN "user" u ON u.id = s.user_id
WHERE spent >= limit_value
ORDER BY CASE subject_kind WHEN 'user' THEN 0 WHEN 'group' THEN 1 ELSE 2 END, CASE period WHEN 'day' THEN 0 ELSE 1 END, g.name
LIMIT 1;
```

`$3` is the clock (`now`, UTC date), injected so tests cross day and month boundaries. It uses `llm_usage_daily_principal_day` and
`llm_usage_daily_channel_day`; with no applicable budgets it is one cheap indexed read of `usage_budget`. `Exhausted { subject_kind,
subject_label (username, group name, channel instance id), period, resets_at }`; `resets_at` is the next UTC midnight or the first of the
next UTC month. The same CTE shape (budget rows with their `spent` and the period's `unpriced_calls`) backs `GET /admin/usage/budgets`.

### 6.2 Semantics

Exhausted means `spent >= limit`; the call is refused before it starts. A cost budget counts unpriced calls as 0 cost; they are visible as
`unpriced_calls` beside `spent`. A budget-read error fails open (D21'). Mid-turn: a turn that exhausts its budget during a model call ends
at the next check with the refusal text as its terminal message.

### 6.3 PUT guard (point-in-time)

`PUT` of a `cost_usd` budget is refused with 422 `unpriced_models` when any model in this set has no price: `KUBECLAW_MODEL` + the `model`
of every agent profile in the store + every gateway allow-listed model (messages list, which defaults to `[KUBECLAW_MODEL]`, chat list,
embeddings list; all finite at startup). The error lists the models. The guard does not cover later drift, which is covered by: a startup
WARN listing unpriced models whenever a cost budget exists, `unpriced_calls` beside `spent`, and a WARN logged on agent profile
create/update when a cost budget exists and the profile's model is unpriced (no refusal there). Token budgets need no prices.

## 7. Error texts (verbatim)

- Turn (`TurnError::UsageBudgetExceeded`, rendered like quota, `wire_error_text`):
  `usage budget reached (<subject>, <period>); resets at <RFC3339 UTC>`, where `<subject>` is `user <username>`, `group <name>` or
  `channel <id>`, e.g. `usage budget reached (group eng, month); resets at 2026-01-01T00:00:00Z`.
- Subagent: run status `failed`, reason = the same text.
- Gateway: HTTP 429, type `rate_limit_error`, message `usage_budget_exceeded: ` followed by the turn text (`usage budget reached (<subject>, <period>); resets at
  <RFC3339 UTC>`), header `Retry-After` = whole seconds to the reset (min 1). New `Reason::UsageBudgetExceeded { subject, period, resets_at }`
  in `gateway/error.rs`; the existing `nested_budget_exceeded` text is unchanged.
- Startup: `KUBECLAW_MODEL_PRICES entry "<entry>": <reason>`; `KUBECLAW_RETENTION_USAGE_DAILY_DAYS must be at least 32 (the longest month); got <n>`.
- PUT guard 422 code `unpriced_models`: `cost budgets need a price for every model the deployment can call; no price for: <m1>, <m2>`.

## 8. Admin API

Grants: `admin:usage` (reads `Access::read`, writes `Access::admin`); added to the grant list in ADMIN-API.md and the role docs. All routes
registered in `admin/mod.rs` (new `admin/usage_routes.rs`), authz rows in `admin/access.rs` tests as for quota.

### 8.1 Subjects

Path format: user = username (or id), group = name, channel instance = id, each URL-encoded (`svc:docs` -> `svc%3Adocs`). Bodies use
`{"subject": {"user": "<username or id>"} | {"group": "<name>"} | {"channel_instance": "<id>"}}`. Responses and the CLI show names for
users and groups (`{"user": "alice"}`, `{"group": "eng"}`), never bare ids. Unknown subject: 404 (as quota); a deleted-then-seen id in a
report row renders as the id string.

### 8.2 Routes

| Method, path | Grant | Notes |
|---|---|---|
| `PUT /admin/usage/budgets` | admin | body `{"subject": {...}, "metric": "tokens"\|"cost_usd", "period": "day"\|"month", "limit": <n>}`; `limit` is a positive JSON integer for `tokens` and a decimal string with at most 6 fraction digits for `cost_usd` (`"25.50"`). `201` created, `200` updated, body = the budget as in GET. `400` both/neither subject, bad metric/period/limit; `404` unknown subject; `422 unpriced_models` (6.3) |
| `GET /admin/usage/budgets` | read | list `{subject, metric, period, limit, spent, unpriced_calls, resets_at}` (`spent` in the limit's unit; `unpriced_calls` in the current period) |
| `GET /admin/usage/budgets/:subject_kind/:subject/:metric/:period` | read | one budget; `400` unknown kind/metric/period; `404` absent |
| `DELETE /admin/usage/budgets/:subject_kind/:subject/:metric/:period` | admin | `204`; `404` absent; applies from the next model call |
| `GET /admin/usage` | read | report from the rollup |
| `GET /admin/usage/calls` | read | ledger rows, paged |

`GET /admin/usage` query: `from`, `to` (UTC dates, inclusive, default: the current month to today; `400` when `from > to`, malformed, or the
span exceeds 400 days), `group_by` (`user|group|channel_instance|model|day|source`, default `user`), filters `user`, `group`,
`channel_instance`, `model`, `source`. Response `{"from","to","group_by","rows":[{"key": "...", "tokens", "input_tokens",
"cache_creation_tokens", "cache_read_tokens", "output_tokens", "cost_usd": "<decimal string>", "calls", "unpriced_calls"}]}`, ordered by key
(`day` ascending, others by `tokens` descending). `group_by=group` attributes a user's spend to every group the user is currently in (so rows
overlap; documented) and adds nothing for users in no group. `cost_usd` sums priced calls only.

`GET /admin/usage/calls` query: `from`, `to` (timestamps), `user`, `channel_instance`, `model`, `source`, `limit` (1..=500, default 100),
`cursor`. Rows `{id, created_at, user, channel_instance, conversation_id, turn_id, agent_run_id, source, via, model, input_tokens,
cache_creation_tokens, cache_read_tokens, output_tokens, cost_usd|null}`, newest first, `next_cursor` (keyset on `(created_at, id)`). Only the
ledger window (`KUBECLAW_RETENTION_USAGE_DAYS`) exists.

Budget changes are logged by tracing (`admin usage budget set` / `removed`), as quota changes are; quota changes are not in `authz_audit`, so
neither are these.

## 9. CLI (`kubeclaw-admin`)

- `usage report [--from D] [--to D] [--group-by user|group|channel-instance|model|day|source] [--user U] [--group G] [--channel-instance C] [--model M] [--source S] [--json]`
- `usage calls [--from T] [--to T] [--user U] [--channel-instance C] [--model M] [--source S] [--limit N] [--json]` (follows the cursor to the limit)
- `usage budget set (--user U | --group G | --channel-instance C) --metric tokens|cost-usd --period day|month --limit N`
- `usage budget list|show|remove` (`show` and `remove` take the same subject flags plus `--metric --period`)

Path segments come from the same subject-pair helper as quota (`kubeclaw-admin.rs`, "The `(subject_kind, subject)` path segments of a
quota item URL"), extended with `group` and URL-encoding.

## 10. Metrics

No principal label anywhere (bounded cardinality: the model set is operator-configured).

| Metric | Type | Labels |
|---|---|---|
| `kubeclaw_llm_tokens_total` | counter | `source`, `class` (`input`, `cache_creation`, `cache_read`, `output`), `model` |
| `kubeclaw_llm_cost_microusd_total` | counter | `source`, `model` |
| `kubeclaw_llm_calls_total` | counter | `source`, `model`, `priced` (`true`/`false`) |
| `kubeclaw_budget_refusals_total` | counter | `subject_kind`, `metric` |
| `kubeclaw_usage_write_failures_total` | counter | none |
| `kubeclaw_budget_check_failures_total` | counter | none |
| `kubeclaw_llm_usage_unmeasured_total` | counter | `source` |
| `kubeclaw_retention_deleted_total` | counter | existing, new `class` values `usage`, `usage_daily` |

Registered with the process metrics (`crates/coordinator/src/metrics.rs` family table, series created at 0). `kubeclaw_agent_tokens_total`
is kept.

## 11. Config, retention and erase

- `KUBECLAW_MODEL_PRICES` (5.1), `KUBECLAW_RETENTION_USAGE_DAYS` (default 90, `0` keeps forever, else `1..=3650`),
  `KUBECLAW_RETENTION_USAGE_DAILY_DAYS` (default 400, `0` keeps forever, else `32..=3650`; `1..=31` is a startup error). Parsing follows the
  other `KUBECLAW_RETENTION_*_DAYS` settings in `config.rs` (digits only). The `usage_daily` keep-forever setting still satisfies the floor.
- Retention: store batch deletes `prune_usage_batch` (ledger, `created_at < cutoff`, ordered by `llm_usage_created`) and
  `prune_usage_daily_batch` (`day < cutoff`, served by the primary key), same batch size, cap and timeouts as the other classes
  (`crates/store/src/retention.rs`); classes `usage` and `usage_daily` appended to `CLASSES`, skipped when 0.
- Erase: `principal_erase.rs` deletes the principal's `llm_usage`, `llm_usage_daily` and `usage_budget` (`user_id`) rows in its
  transaction (the user row stays as a disabled tombstone, so no cascade fires); `PrincipalEraseCounts.usage_rows_removed` (ledger + rollup
  rows), included in "erased something". Group totals shrink accordingly (documented).
- Startup: after config, if a cost budget exists and any model in the 6.3 set is unpriced, one WARN lists them.

## 12. Tests

Store (`crates/store/tests`, `crates/store/src/usage.rs` unit): `record` upserts ledger and rollup in one transaction; concurrent recorders
sum; `tokens` excludes `cache_read`; budget check for user, group (current members), channel, none, day vs month with an injected
clock across a UTC day and month boundary; ordering of the reported budget; reports by every `group_by`; calls paging; budgets CRUD and the
CHECK/unique constraints; group/channel delete cascades budgets; retention batch deletes (ledger and rollup); erase removes ledger, rollup
and budgets and keeps the tombstone.

Coordinator integration (`crates/coordinator/tests`, fake LLM with the usage split): turn, subagent, compaction and gateway (messages,
chat, embeddings, buffered and streamed) calls are recorded with the right source/model/principal/channel and priced cost; unpriced model
= NULL cost and `unpriced_calls`; refusal before the first call and mid-turn after the second model call; subagent run fails with the
text; gateway 429 body and `Retry-After`; compaction recorded and never refused; group budget and membership; anonymous recorded and
channel-budgeted, and a user budget on `anonymous` caps it; a gateway call without channel instance ignores channel budgets; embeddings metered and
refused; a gateway stream without usage is unmeasured (counter, no row); fail-open on a broken budget read (turn and gateway proceed,
counter); write failure continues; strict price parsing (each error), retention floor startup error; PUT guard 422 and its model set;
admin routes (authz table, status codes, report shapes, subject encoding); retention classes through `run_pass`; metrics exposed.
Docs tests: `docs_admin_api`, `docs_derived` (CLI/INSTALL), `docs_env_reference` pass with the new sections and variables.

e2e (`e2e/tests/usage_budgets.rs`, real cluster, fake-llm already emitting usage): a tiny per-user token budget, the first message
answered, the second refused with the verbatim text, `/admin/usage` shows the spend, the budget lists `spent >= limit`.

## 13. Docs to update

- `docs/INSTALL.md`: new section "Usage accounting and budgets" (what is recorded, prices syntax and example, budget semantics incl. groups,
  channel scope, day/month UTC, overshoot bound D29, unpriced handling, retention and its floor, erase, fail-open, invisible spend, the
  channel re-creation note, a worked example with the CLI); Metrics table rows; env reference rows for the three variables; Retention table
  rows; migration 0092 in the upgrade notes.
- `docs/ADMIN-API.md`: new section "Usage and budgets", `admin:usage` in the grant list.
- `docs/scenario-gaps.md`: the row becomes `present`, with the remaining limits (list below) in the body.
- `docs/PROJECT-STATE.md`, `CHANGELOG.md`, `docs/DOC-TESTS.md` (new tests listed).

## 14. Residual risks (documented)

- Overshoot: at most one model call per concurrent in-flight model call (D29).
- Fail-open: a budget-read error lets the call through, turns and gateway alike, with a log and counter; accounting write failures
  undercount.
- Invisible spend: calls without a usage block, dropped gateway streams and upstream errors are unrecorded (counter only); non-priced
  models' cost is invisible to cost budgets (reported as `unpriced_calls`).
- Group totals move with membership; the same user's spend appears in every one of its groups; erase shrinks group totals.
- A channel instance re-created under the same id inherits the old period's spend until retention clears it.
- Prices are static env: a price change affects only later calls; no historical re-pricing.
- Rounding: cost rounds half-up to micro-USD per call.
- No self-service view of one's own usage (follow-up); no invoices; no per-model budgets; UTC periods only.

## 15. Errata (found in review, after the first build)

- The CLI flag for a budget limit is `--max` (the global `--limit` is the page size and clashed).
- The channel reply summary is recorded as source `turn` and is never refused (the answer already exists); compaction is recorded and never refused.
- A subagent run's final report call IS budget-checked: a refusal skips the call and the run keeps its own outcome and last text.
- The first-iteration check runs in `admit_input` after the disabled-principal check and BEFORE the quota check (the budget check consumes
  nothing), so a budget-refused turn persists no user row, consumes no task follow-up and costs no `llm_turn` quota unit; the loop still
  checks before every model call.
- `GET /admin/usage/budgets` is paged: `{items, next_cursor}`; an unknown `source` filter is `400 invalid_source`.
- The refusal texts are unified on the comma form: the gateway message is `usage_budget_exceeded: ` + the turn text (section 7).
- Usage is recorded exactly once however a call ends: a drop guard (`usage::RecordOnDrop`) records on a spawned task when the future is
  cancelled, times out or the gateway client disconnects; nothing measured, or no runtime, counts `kubeclaw_llm_usage_unmeasured_total`.
  Recording uses the coordinator clock (`record_at`), like the check. The check query is a `UNION ALL` of one indexable branch per subject
  kind and orders ties by `metric, id`.
- Residual risk 410: a usage write spawned by the drop guard while the runtime is shutting down can be lost uncounted (neither in the ledger
  nor in the unmeasured counter); spend can be undercounted by the calls cut off at a coordinator stop.
- Migration `0092`'s comment on `llm_usage.principal` ("anonymous is not a user row") is wrong: the anonymous principal IS a user row
  (migration 0010; D27). The `.sql` is not edited (an applied migration's checksum must not change); the column has no foreign key either way.
