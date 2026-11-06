-- Background task progress notes and final-output spill (docs/specs/2026-10-30-v2-task-progress-and-output.md 4.5).
-- tool_manifest.background_reporting: the manifest flag that gives a background Job a task-mode delegation and the gateway URL
-- even with an empty `uses`. task.output_*: the staging counter and the one finished output (a blob of the task's channel
-- instance) a Job uploads through the gateway; task_output_chunk holds the chunks while staging.
-- Locking (as for 0053): the new `task` columns are metadata-only (a constant default); each ADD CONSTRAINT takes a brief
-- ACCESS EXCLUSIVE lock on `task` and scans it once. The new `task` indexes are partial and start (nearly) empty.
ALTER TABLE tool_manifest
    ADD COLUMN background_reporting BOOLEAN NOT NULL DEFAULT false,
    ADD CONSTRAINT tool_manifest_reporting_needs_background
        CHECK (NOT background_reporting OR background_deadline_seconds IS NOT NULL);

ALTER TABLE task
    ADD COLUMN output_staged BIGINT NOT NULL DEFAULT 0
        CHECK (output_staged >= 0 AND output_staged <= 67108864),
    ADD COLUMN output_sha256 TEXT CHECK (output_sha256 ~ '^[0-9a-f]{64}$'),
    ADD COLUMN output_size BIGINT CHECK (output_size > 0 AND output_size <= 67108864),
    ADD CONSTRAINT task_output_shape CHECK ((output_sha256 IS NULL) = (output_size IS NULL)),
    ADD CONSTRAINT task_output_job_only
        CHECK (source = 'job' OR (output_staged = 0 AND output_sha256 IS NULL));

CREATE TABLE task_output_chunk (
    task_id UUID   NOT NULL REFERENCES task (id) ON DELETE CASCADE,
    seq     BIGINT NOT NULL CHECK (seq >= 0),
    bytes   BYTEA  NOT NULL CHECK (octet_length(bytes) BETWEEN 1 AND 4194304),
    PRIMARY KEY (task_id, seq)
);

-- the status sweep (spec 4.6): only rows with staging or a pending output are in it
CREATE INDEX task_output_cleanup_idx ON task (ended_at)
    WHERE output_staged > 0 OR output_sha256 IS NOT NULL;
-- the orphan-sweep exemption (spec 4.8) and the delivery lookup
CREATE INDEX task_output_sha256_idx ON task (output_sha256, channel_instance_id)
    WHERE output_sha256 IS NOT NULL;
