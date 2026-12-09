-- Tool output rules gain an opt-in scope for nested results (a capability's /mcp result forwarded through the workload gateway).
-- A constant default: no table rewrite. Existing rules keep applying to model-facing results only.
ALTER TABLE tool_output_rule ADD COLUMN apply_to_nested BOOLEAN NOT NULL DEFAULT false;
