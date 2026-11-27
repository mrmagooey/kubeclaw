-- crates/store/migrations/0085_channel_output.sql
-- Per-channel output settings (docs/specs/2026-11-27-v2-channel-output.md, O2 and O8). `channel_instance.output` is the operator's
-- cap object `{reply_max, reply_default, tool_activity_max, detail_in_groups}`; `{}` means every default (today's behaviour).
-- `message.delivered_summary` is the summary delivered for a final assistant row (summary reply mode); NULL = none.
ALTER TABLE channel_instance ADD COLUMN output JSONB NOT NULL DEFAULT '{}'::jsonb;
ALTER TABLE message ADD COLUMN delivered_summary TEXT NULL;
