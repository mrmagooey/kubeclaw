-- crates/store/migrations/0086_agent_profile_thinking.sql
-- docs/specs/2026-11-27-v2-subagent-thinking.md S1: opt-in model thinking budget of a subagent profile.
-- NULL = inherit the deployment budget (KUBECLAW_THINKING_BUDGET_TOKENS), 0 = off, n >= 1024 = this budget.
-- The upper bound (below the profile's effective max output tokens) is checked by the admin route and again at run start.
ALTER TABLE agent_profile ADD COLUMN thinking_budget_tokens INTEGER
    CONSTRAINT agent_profile_thinking_budget_check
    CHECK (thinking_budget_tokens IS NULL OR thinking_budget_tokens = 0 OR thinking_budget_tokens >= 1024);
