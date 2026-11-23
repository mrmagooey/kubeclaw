-- crates/store/migrations/0073_agent_hardening.sql
--
-- Subagent hardening (docs/specs/2026-11-23-v2-subagent-hardening.md D1): the chain depth of the turn that created a task or
-- started an agent run. Inbound and scheduled turns are depth 0; a follow-up turn is 1 + the deepest task it delivers.
ALTER TABLE task ADD COLUMN chain_depth INT NOT NULL DEFAULT 0 CHECK (chain_depth >= 0);
ALTER TABLE agent_run ADD COLUMN chain_depth INT NOT NULL DEFAULT 0 CHECK (chain_depth >= 0);
