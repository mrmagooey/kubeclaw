-- crates/store/migrations/0005_conversation.sql

-- Scoped to (channel_instance, conversation_ref) per architecture spec §7
-- step 4 / §6.1: this pair, not any user identity, is what a turn's history
-- hangs off. No `principal` column here -- the M2a interface contract's
-- ConversationRow carries none, because principal resolution happens
-- per-turn (inbound: resolve_principal; originated: the schedule's pinned
-- principal), not once at conversation-creation time.
CREATE TABLE conversation (
    id                  UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    channel_instance_id TEXT NOT NULL REFERENCES channel_instance(id) ON DELETE CASCADE,
    conversation_ref    TEXT NOT NULL,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (channel_instance_id, conversation_ref)
);

-- content is JSONB, not TEXT: a turn's message content is structured (tool
-- calls, tool results, multi-block replies), mirroring the M2a interface
-- contract's `Message.content: serde_json::Value`, which in turn mirrors
-- the LlmProvider's own message shape.
CREATE TABLE message (
    id              BIGSERIAL PRIMARY KEY,
    conversation_id UUID NOT NULL REFERENCES conversation(id) ON DELETE CASCADE,
    role            TEXT NOT NULL CHECK (role IN ('user', 'assistant', 'tool')),
    content         JSONB NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX message_conversation_idx ON message(conversation_id, created_at, id);
