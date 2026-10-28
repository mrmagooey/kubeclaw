-- crates/store/migrations/0056_registration_policy.sql
-- Registration policy (docs/specs/2026-10-27-v2-registration-policy.md): a `pending` user status, `created_at`, and the
-- single-row policy table. build.rs already re-runs when this directory changes.

-- Drop whatever CHECK constrains "user".status (looked up, not guessed), then re-add it widened.
DO $$
DECLARE c TEXT;
BEGIN
  FOR c IN
    SELECT conname FROM pg_constraint
     WHERE conrelid = '"user"'::regclass AND contype = 'c'
       AND pg_get_constraintdef(oid) LIKE '%status%'
       AND pg_get_constraintdef(oid) LIKE '%disabled%'
  LOOP
    EXECUTE format('ALTER TABLE "user" DROP CONSTRAINT %I', c);
  END LOOP;
END $$;
ALTER TABLE "user" ADD CONSTRAINT user_status_check CHECK (status IN ('active', 'disabled', 'pending'));

-- Nullable with no backfill: rows that pre-date this migration have an unknown creation time. The default applies to new rows only.
ALTER TABLE "user" ADD COLUMN created_at TIMESTAMPTZ NULL;
ALTER TABLE "user" ALTER COLUMN created_at SET DEFAULT now();

CREATE TABLE registration_policy (
    id                    INT PRIMARY KEY CHECK (id = 1),
    mode                  TEXT NOT NULL CHECK (mode IN ('open', 'closed', 'approval')),
    allowed_groups        TEXT[] NOT NULL DEFAULT '{}',
    allowed_email_domains TEXT[] NOT NULL DEFAULT '{}',
    pending_max           INT NOT NULL CHECK (pending_max BETWEEN 1 AND 100000),
    updated_at            TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_by            UUID NULL
);
INSERT INTO registration_policy (id, mode, pending_max) VALUES (1, 'open', 1000);
