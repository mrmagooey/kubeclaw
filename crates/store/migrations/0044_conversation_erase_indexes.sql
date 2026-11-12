-- crates/store/migrations/0044_conversation_erase_indexes.sql
--
-- #50 conversation erase (docs/specs/2026-10-14-v2-conversation-deletion.md section 7). The erase transaction matches
-- task and schedule rows by (channel_instance_id, conversation_ref) while holding the channel-instance advisory lock.
-- The existing task_conversation_idx / schedule_conversation_idx both lead with `principal`, which the erase does not
-- know, and both tables never shrink (rows are permanent / soft-cancelled), so without these the match is a sequential
-- scan under that lock. No column, constraint or trigger changes.
CREATE INDEX task_instance_ref_idx ON task (channel_instance_id, conversation_ref);
CREATE INDEX schedule_instance_ref_idx ON schedule (channel_instance_id, conversation_ref);
