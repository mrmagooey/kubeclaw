-- Per-tool writable scratch size (docs/specs/2026-10-25-v2-tool-scratch.md S13). NULL = the default (256 MiB).
-- Nullable with no default: metadata-only; the CHECK is the schema's range (1..=65536) at the storage level.
ALTER TABLE tool_manifest
    ADD COLUMN scratch_mib INTEGER NULL CHECK (scratch_mib BETWEEN 1 AND 65536);
