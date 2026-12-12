-- Coordinator HA singletons (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D7).
--
-- task.supervisor_instance: the coordinator instance (coordinator_instance.id) whose process supervises a background Job row. NULL on a
-- pre-migration row; a NULL or dead supervisor makes the row an orphan the leader adopts.
-- capability_health.writer: the coordinator instance that wrote the row, so writes of two replicas are ordered by arrival at the
-- database while one writer's own writes stay ordered by `seq`. NULL for a writer without an identity.
-- Both are nullable and carry no foreign key: a coordinator_instance row is pruned after 7 days and a stale id reads as dead.
ALTER TABLE task ADD COLUMN supervisor_instance uuid;
ALTER TABLE capability_health ADD COLUMN writer uuid;

-- The distinct-supervisors query (`task::foreign_supervisors`) reads only live Job rows (running or unreaped), a handful in a table that
-- never shrinks; without this it is a sequential scan of the whole table. The two row-listing queries need no new index: they are
-- served by task_job_running_idx and task_job_reap_idx, and the supervisor test is a cheap filter on those few rows.
CREATE INDEX task_job_supervisor_idx ON task (supervisor_instance)
    WHERE source = 'job' AND supervisor_instance IS NOT NULL AND (status = 'running' OR job_reaped_at IS NULL);
