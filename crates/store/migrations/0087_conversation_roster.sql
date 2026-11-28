-- crates/store/migrations/0087_conversation_roster.sql
-- Conversation roster (docs/specs/2026-11-27-v2-activity.md section 10): the members of a GROUP conversation as last reported by an
-- adapter_attested adapter, resolved to principals; `conversation.roster_reported_at` is the database-clock time of that report.
CREATE TABLE conversation_member (
    conversation_id UUID NOT NULL REFERENCES conversation(id) ON DELETE CASCADE,
    principal UUID NOT NULL REFERENCES "user"(id) ON DELETE CASCADE,
    reported_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (conversation_id, principal)
);
CREATE INDEX conversation_member_principal ON conversation_member (principal);
ALTER TABLE conversation ADD COLUMN roster_reported_at TIMESTAMPTZ NULL;
