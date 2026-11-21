-- crates/store/migrations/0071_tool_call_rationale.sql
--
-- Tool-call rationale (docs/specs/2026-11-21-v2-tool-call-rationale.md D9): the model's stated reason for a tool call,
-- already sanitized (single line, no control or format characters, at most 500 characters). UNTRUSTED model text kept
-- for display and audit only; it is never an input to a decision and never part of the arguments digest. Additive and
-- nullable: NULL for every call without a rationale and for every row written before this migration.

ALTER TABLE approval_request ADD COLUMN rationale TEXT;
ALTER TABLE authz_audit ADD COLUMN rationale TEXT;
