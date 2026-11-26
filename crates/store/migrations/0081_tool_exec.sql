-- docs/specs/2026-11-26-v2-exec-templates.md E2/E3: an optional command template on a tool. NULL = a wrapper tool exactly as before.
-- Validated by the coordinator at registration (jobs/exec_template.rs) and again where the row is loaded; no CHECK here, the grammar is
-- richer than a constraint can say.
ALTER TABLE tool_manifest ADD COLUMN exec JSONB NULL;
COMMENT ON COLUMN tool_manifest.exec IS 'command template ({argv, stdin?, cwd?, timeout_seconds?, output_max_bytes?, allow_dash?, paths?}); NULL = wrapper tool';
