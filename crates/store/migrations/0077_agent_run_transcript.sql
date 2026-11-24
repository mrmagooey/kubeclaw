-- docs/specs/2026-11-24-v2-agent-run-transcripts.md T2, T14: a background run's persisted transcript, the resume bookkeeping and the
-- execution number that fences an old execution of the same process. The rows live only while the run does (T3).
CREATE TABLE agent_run_message (
    run_id            UUID        NOT NULL REFERENCES agent_run (id) ON DELETE CASCADE,
    seq               INT         NOT NULL CHECK (seq >= 1),
    role              TEXT        NOT NULL CHECK (role IN ('user', 'assistant', 'tool')),
    content           JSONB       NOT NULL,
    prompt_tokens     INT,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (run_id, seq)
);
ALTER TABLE agent_run ADD COLUMN resume_count INT NOT NULL DEFAULT 0;
ALTER TABLE agent_run ADD COLUMN compactions INT NOT NULL DEFAULT 0;
ALTER TABLE agent_run ADD COLUMN resumable BOOL NOT NULL DEFAULT true;
ALTER TABLE agent_run ADD COLUMN execution INT NOT NULL DEFAULT 0;
ALTER TABLE agent_run ADD COLUMN transcript_summary TEXT;
ALTER TABLE agent_run ADD COLUMN compacted_through_seq INT;
