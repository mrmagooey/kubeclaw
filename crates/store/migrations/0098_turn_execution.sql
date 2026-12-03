-- docs/specs/2026-12-03-v2-scenario-review-fixes.md cycle SR5 (S3-1, T1): the execution epoch of a turn row. It starts at 0 and increases by one
-- on EVERY re-execution under the same turn id (a resume takeover, a scheduled pre_input re-run, a young queued re-run), so a turn-mode delegation
-- token minted by an earlier attempt of the turn is refused at the gateway once a later attempt is live. `resume_count` cannot serve: it counts
-- only the takeovers for resume and is bounded by KUBECLAW_TURN_MAX_RESUMES.
ALTER TABLE turn ADD COLUMN execution INT NOT NULL DEFAULT 0 CHECK (execution >= 0);
