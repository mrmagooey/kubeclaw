-- Spec docs/specs/2026-10-20-v2-system-prompt-and-turn-pre-args.md §3.1: an operator-set system prompt per channel
-- instance. NULL = none (the deployment default, if any, applies).
ALTER TABLE channel_instance ADD COLUMN system_prompt TEXT;
COMMENT ON COLUMN channel_instance.system_prompt IS 'Operator system prompt for this instance''s turns; NULL = use the deployment default';
