-- docs/specs/2026-10-22-v2-tool-approval.md section 3.3: tools and capability tools that need the user's /approve.
-- Defaults keep today's behaviour: nothing is gated.
ALTER TABLE tool_manifest ADD COLUMN requires_approval BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE capability_manifest ADD COLUMN approval_tools JSONB NOT NULL DEFAULT '[]';
COMMENT ON COLUMN tool_manifest.requires_approval IS 'every call is held until the turn''s user answers /approve or /deny';
COMMENT ON COLUMN capability_manifest.approval_tools IS 'array of the capability''s own tool names (or "*") whose calls need /approve; hooks are never gated';
