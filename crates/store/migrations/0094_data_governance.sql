-- docs/specs/2026-12-01-v2-data-governance.md section 5: conversation retention (per-instance override, per-conversation hold),
-- the pending self-erasure confirmation, and the post-restore marker.
ALTER TABLE channel_instance
  ADD COLUMN conversation_retention_days INT NULL
  CHECK (conversation_retention_days IS NULL OR conversation_retention_days BETWEEN 0 AND 3650);

ALTER TABLE conversation ADD COLUMN retention_hold BOOLEAN NOT NULL DEFAULT false;

CREATE TABLE self_erase_request (
  principal           UUID NOT NULL REFERENCES "user"(id) ON DELETE CASCADE,
  channel_instance_id TEXT NOT NULL REFERENCES channel_instance(id) ON DELETE CASCADE,
  conversation_ref    TEXT NOT NULL,
  created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
  expires_at          TIMESTAMPTZ NOT NULL,
  PRIMARY KEY (principal, channel_instance_id, conversation_ref)
);
CREATE INDEX self_erase_request_expires_idx ON self_erase_request (expires_at);

-- The statement between these markers is copied byte-for-byte (after whitespace normalisation) into
-- deploy/components/postgres-backup/restore.sh; crates/store/tests/restore_marker_ddl.rs keeps the two equal.
-- BEGIN kubeclaw_restore
CREATE TABLE IF NOT EXISTS kubeclaw_restore (
  id          BIGSERIAL PRIMARY KEY,
  restored_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
  dump        TEXT,
  released_at TIMESTAMPTZ,
  released_by UUID
);
-- END kubeclaw_restore
