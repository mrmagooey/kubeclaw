-- Task progress note (docs/specs/2026-10-24-v2-tool-grants-and-task-progress.md). One short free-text note and its time,
-- written by the capability on a running capability task, read by kubeclaw/list_tasks. The note rule is the description
-- rule of 0029 (Rust: task::valid_description). Kept after the task ends. Nulled by the erase paths.
-- origin_tool: the raw name of the capability tool whose call started the task, so delivery can re-authorize
-- capability:<c>/<tool>. NULL for rows created before this migration, for jobs, and for tools with no safe name.
-- Locking: both columns are nullable with no default (metadata-only); ADD CONSTRAINT takes a brief ACCESS EXCLUSIVE lock
-- and scans `task` once.
ALTER TABLE task
    ADD COLUMN progress_note TEXT
        CHECK (progress_note IS NULL
               OR (char_length(progress_note) BETWEEN 1 AND 200
                   AND progress_note !~ '[\x01-\x1f\x7f-\x9f\u2028\u2029]')),
    ADD COLUMN progress_at TIMESTAMPTZ,
    ADD COLUMN origin_tool TEXT,
    ADD CONSTRAINT task_progress_shape CHECK (progress_note IS NULL OR progress_at IS NOT NULL);
