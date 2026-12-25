-- The principal the channel layer verified for an inbound user message; NULL for an unlinked or anonymous sender, for rows written by the system, and for rows from before this column.
ALTER TABLE message ADD COLUMN sender_principal_id UUID NULL;
COMMENT ON COLUMN message.sender_principal_id IS 'verified sender of an inbound user message; no foreign key (erasing a principal must not be blocked)';
