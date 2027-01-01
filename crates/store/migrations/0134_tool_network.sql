-- Declared egress requirement of a registry tool (docs/specs/2026-10-26-v2-egress-profiles.md, amendment 2027-01-01): the manifest's
-- optional `network: "profile"` says the tool needs an operator egress profile binding; without one every call is refused. NULL = not
-- declared (the tool runs as before). Existing rows need no backfill.
ALTER TABLE tool_manifest ADD COLUMN network TEXT NULL CHECK (network IN ('profile'));
