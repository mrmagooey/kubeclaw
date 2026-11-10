-- docs/specs/2026-11-09-v2-capability-tools.md section 3: an optional tool policy (allow-list, digest pins, description overrides) per
-- capability, and the health prober's record of the surface the server listed. NULL (every existing row) = no policy, no recorded surface.
ALTER TABLE capability_manifest ADD COLUMN tools JSONB NULL;
ALTER TABLE capability_health ADD COLUMN tool_surface JSONB NULL, ADD COLUMN tool_surface_changed_at TIMESTAMPTZ NULL;
COMMENT ON COLUMN capability_manifest.tools IS '{"allow": [...], "pins": {tool: sha256}, "descriptions": {tool: text}} or NULL = no policy';
