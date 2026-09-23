-- crates/store/migrations/0012_context_window.sql
--
-- Context-window management (docs/specs/2026-09-22-v2-context-window.md §3).
-- Append-only: the row with the highest covers_through_message_id is the
-- summary every later prompt starts with, so injection is a pure function of
-- this table (v1 injected its summary only on the turn that produced it).
-- inserted_after_message_id is max(message.id) at insert time: only
-- assistant rows written after it were measured with this summary in the
-- prompt, so only they may anchor the size estimate.
CREATE TABLE conversation_summary (
    id                        BIGSERIAL PRIMARY KEY,
    conversation_id           UUID NOT NULL REFERENCES conversation(id) ON DELETE CASCADE,
    content                   TEXT NOT NULL,
    covers_through_message_id BIGINT NOT NULL REFERENCES message(id),
    inserted_after_message_id BIGINT NOT NULL REFERENCES message(id),
    trigger_estimate_tokens   INT NOT NULL,
    created_at                TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX conversation_summary_latest_idx
    ON conversation_summary(conversation_id, covers_through_message_id DESC);

-- Provider-measured size of the prompt that produced an assistant row.
ALTER TABLE message ADD COLUMN prompt_tokens INT;
