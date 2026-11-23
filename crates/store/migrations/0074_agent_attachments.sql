-- docs/specs/2026-11-23-v2-subagent-attachments.md A7: the attachments a run was given, as `[{handle, sha256, mime, size, name}]`
-- (summaries only, no bytes). Deleted with the row (conversation / principal erasure).
ALTER TABLE agent_run ADD COLUMN attachments JSONB NOT NULL DEFAULT '[]';
