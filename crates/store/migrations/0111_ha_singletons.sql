-- Coordinator HA singletons (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D7).
--
-- task.supervisor_instance: the coordinator instance (coordinator_instance.id) whose process supervises a background Job row. NULL on a
-- pre-migration row; a NULL or dead supervisor makes the row an orphan the leader adopts.
-- capability_health.writer: the coordinator instance that wrote the row, so writes of two replicas are ordered by arrival at the
-- database while one writer's own writes stay ordered by `seq`. NULL for a writer without an identity.
-- Both are nullable, unindexed and carry no foreign key: a coordinator_instance row is pruned after 7 days and a stale id reads as dead.
ALTER TABLE task ADD COLUMN supervisor_instance uuid;
ALTER TABLE capability_health ADD COLUMN writer uuid;
