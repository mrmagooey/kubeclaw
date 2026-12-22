-- docs/specs/2026-12-22-v2-capability-run-approvals.md C13, C17: a request a capability run's park was refused for is stored already terminal.

-- (1) the state CHECK: the inline constraint of migration 0070 (generated name approval_request_state_check; no later migration changes it).
ALTER TABLE approval_request DROP CONSTRAINT approval_request_state_check;
ALTER TABLE approval_request ADD CONSTRAINT approval_request_state_check
    CHECK (state IN ('pending', 'approved', 'denied', 'expired', 'cancelled', 'refused'));

-- (2) the resolution CHECK (migration 0103's list plus the two refusal reasons).
ALTER TABLE approval_request DROP CONSTRAINT approval_request_resolution_check;
ALTER TABLE approval_request ADD CONSTRAINT approval_request_resolution_check
    CHECK (resolution IN ('channel', 'api', 'admin', 'delegate', 'timeout', 'turn_cancelled', 'record_failed', 'coordinator_restart',
                          'repeat_declined', 'approval_backlog'));

-- (3) the shape: a refused row carries a refusal resolution and a decision time, and only a refused row carries a refusal resolution.
ALTER TABLE approval_request ADD CONSTRAINT approval_request_refused_shape
    CHECK ((state = 'refused') = COALESCE(resolution IN ('repeat_declined', 'approval_backlog'), false)
           AND (state <> 'refused' OR (parked AND decided_at IS NOT NULL)));

-- (4) a refused row was never a question to anyone: no `created` event (the stream, the wake signal). The function approval_event_write()
-- (migration 0116) is unchanged; its UPDATE trigger approval_event_resolved never fires for a row that is born terminal.
DROP TRIGGER approval_event_created ON approval_request;
CREATE CONSTRAINT TRIGGER approval_event_created AFTER INSERT ON approval_request
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    WHEN (NEW.state <> 'refused')
    EXECUTE FUNCTION approval_event_write();

-- (5) the per-principal pending count of C8 (the per-task count uses task_parent_idx and agent_run_task_idx; the hourly count uses
-- approval_request_principal_created_idx).
CREATE INDEX approval_request_parked_pending_principal_idx ON approval_request (principal) WHERE parked AND state = 'pending';
