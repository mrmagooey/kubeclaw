-- Usage accounting and budgets (docs/specs/2026-12-01-v2-usage-budgets.md section 4): the per-call ledger, the daily rollup the
-- budget check and reports read, and the usage budgets.

CREATE TABLE llm_usage (
    id                    BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    created_at            TIMESTAMPTZ NOT NULL DEFAULT now(),
    principal             UUID        NOT NULL,                 -- no FK: anonymous is not a user row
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
