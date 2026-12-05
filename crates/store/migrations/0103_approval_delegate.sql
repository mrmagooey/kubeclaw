-- crates/store/migrations/0103_approval_delegate.sql
-- docs/specs/2026-12-05-v2-delegated-access.md D9, D10: a delegate holding `approvals_decide` (and the tool grant) can approve or deny
-- another user's approval. The resolution is `delegate`; the deciding delegate and the grant that allowed it are stored on the row.
-- No foreign keys, as on the rest of this table (migration 0070): erasing a user never blocks on or cascades into approval history.
-- Erasing the DELEGATE clears both columns (the grant row is deleted with it); the row keeps `resolution = 'delegate'`.
ALTER TABLE approval_request DROP CONSTRAINT approval_request_resolution_check;
ALTER TABLE approval_request ADD CONSTRAINT approval_request_resolution_check
    CHECK (resolution IN ('channel', 'api', 'admin', 'delegate', 'timeout', 'turn_cancelled', 'record_failed', 'coordinator_restart'));
ALTER TABLE approval_request ADD COLUMN decided_by_delegate UUID;
ALTER TABLE approval_request ADD COLUMN decided_grant_id UUID;
CREATE INDEX approval_request_decided_by_delegate_idx ON approval_request (decided_by_delegate) WHERE decided_by_delegate IS NOT NULL;
