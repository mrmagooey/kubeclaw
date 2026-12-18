-- crates/store/migrations/0119_ha_active_mode.sql
-- docs/specs/2026-12-11-v2-coordinator-ha.md R11 (active mode): two lookups that were table scans or impossible.
-- 1. `schedule.last_turn_id` (0009) is read by the turn -> schedule mapping; no index backed it, and with several replicas reading it
--    the scan is paid on every one.
-- 2. `agent_run.activity_turn_id`: a background run's activity entry id is a fresh random turn id, so a replica that does not hold the run
--    could not find its owner from the entry id. The run start records it (owner- and execution-conditional).
-- Both are additive: a nullable column and partial indexes.
CREATE INDEX schedule_last_turn_id_idx ON schedule (last_turn_id) WHERE last_turn_id IS NOT NULL;

ALTER TABLE agent_run ADD COLUMN activity_turn_id text;

CREATE INDEX agent_run_activity_turn_id_idx ON agent_run (activity_turn_id) WHERE activity_turn_id IS NOT NULL;
