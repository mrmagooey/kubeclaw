-- crates/store/migrations/0069_channel_instance_group_policy.sql
-- Per-channel-instance group policy (docs/superpowers/specs/2026-11-15-group-policy-members-design.md): `dm_only` (default) keeps group
-- conversations refused; `members` lets an adapter_attested channel run them. Existing rows take the default.
ALTER TABLE channel_instance
    ADD COLUMN group_policy TEXT NOT NULL DEFAULT 'dm_only' CHECK (group_policy IN ('dm_only','members'));
