-- Signal bus (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D8, HA-D10).
--
-- turn.cancel_requested_at / cancel_requested_by: a cancel written by any replica to a turn row it may not own. The owner's cancel poll
-- (and R7's resume gate after a failover) reads the flag; NOTIFY kc_cancel only makes that quicker. cancel_requested_by has no foreign
-- key: a principal erase must not fail on, or rewrite, a request that is already on the row.
ALTER TABLE turn
    ADD COLUMN cancel_requested_at timestamptz,
    ADD COLUMN cancel_requested_by uuid;

CREATE INDEX turn_cancel_requested_idx ON turn (owner_instance)
    WHERE cancel_requested_at IS NOT NULL AND state <> 'ended';
