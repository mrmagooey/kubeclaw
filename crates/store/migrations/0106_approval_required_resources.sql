-- docs/specs/2026-12-06-v2-api-consistency.md O3: the `invoke` resources the owner's call needed (tool or capability tool, agent profile,
-- sandbox, every credential, every volume class), recorded at gate time. A delegate may decide only with a grant on EVERY one of them.
-- NULL on rows written before this migration (no backfill): such an approval is not decidable by a delegate. Never sent to a client.
ALTER TABLE approval_request ADD COLUMN required_resources TEXT[];
