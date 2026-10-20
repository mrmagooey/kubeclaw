-- Forgejo #122 #123: optional per-hook configuration of a capability (docs/specs/2026-10-19-v2-attachment-hook-contract.md
-- section 2). An object keyed by hook name (either spelling; the key canonicalises to a hook the manifest declares), values
-- objects with `budget_secs` (integer 1-30, turn hooks only) and `mime` (array of 1-16 `type/*` or `type/subtype`, on_attachment
-- only). Empty = none: every existing row keeps today's behaviour (10 s budget, every attachment). A stored value is never
-- re-validated, so readers clamp or ignore out-of-range members.
ALTER TABLE capability_manifest ADD COLUMN hook_config JSONB NOT NULL DEFAULT '{}';
COMMENT ON COLUMN capability_manifest.hook_config IS 'per-hook settings keyed by hook name: {"kubeclaw.on_attachment": {"mime": ["image/*"]}, "kubeclaw.on_turn_pre": {"budget_secs": 20}}';
