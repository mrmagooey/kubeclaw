-- docs/specs/2026-12-01-v2-turn-resume.md section 5: what a restart needs to continue a `running` turn from its durable transcript.
-- `resume` is NULL until written (scheduled fire tx: phase `pre_input`; the input commit: phase `input`); it holds ids and origin
-- flags, never message text or hook output. `resume_count` counts the takeovers for resume (bounded by KUBECLAW_TURN_MAX_RESUMES).
ALTER TABLE turn
  ADD COLUMN resume JSONB,
  ADD COLUMN resume_count INT NOT NULL DEFAULT 0 CHECK (resume_count >= 0);
