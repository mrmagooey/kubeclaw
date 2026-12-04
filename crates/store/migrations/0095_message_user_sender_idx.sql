-- Data governance errata E13 (docs/specs/2026-12-01-v2-data-governance.md): a principal erase finds the principal's direct conversations
-- through the sender of their user messages instead of scanning every direct conversation. Partial index over the user rows that carry a
-- recorded sender. Plain CREATE INDEX, not CONCURRENTLY: migrations run in a transaction (see 0089). The one-time build scans the message
-- table under a lock that blocks writes to it; it runs at startup, before any listener serves, and adds that time to that one startup.
CREATE INDEX IF NOT EXISTS message_user_sender_idx
    ON message (native_identity)
    WHERE role = 'user' AND native_identity IS NOT NULL;
