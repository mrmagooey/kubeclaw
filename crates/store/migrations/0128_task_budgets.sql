-- Task budgets: a narrowing-only model-spend ceiling on the root of a capability task tree (docs/specs/2026-12-26-v2-task-budgets.md) and
-- the counters the usage recorder adds to. Additive; the new columns are nullable or default to zero, so no row is rewritten and no index is
-- added (the counter is only ever read and updated by primary key).
ALTER TABLE task
    ADD COLUMN budget_tokens        BIGINT NULL,
    ADD COLUMN budget_cost_microusd BIGINT NULL,
    ADD COLUMN spent_tokens         BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN spent_cost_microusd  BIGINT NOT NULL DEFAULT 0;

ALTER TABLE task
    ADD CONSTRAINT task_budget_tokens_range CHECK (budget_tokens IS NULL OR (budget_tokens > 0 AND budget_tokens <= 1000000000000)),
    ADD CONSTRAINT task_budget_cost_range CHECK (budget_cost_microusd IS NULL OR (budget_cost_microusd > 0 AND budget_cost_microusd <= 1000000000000)),
    ADD CONSTRAINT task_budget_capability_only CHECK (source = 'capability' OR (budget_tokens IS NULL AND budget_cost_microusd IS NULL));
