-- crates/store/migrations/0024_signed_webhook_verification.sql
--
-- Risk 97 gap-closure: adds `signed_webhook` as a fourth, parameterised
-- channel_manifest.verification scheme (docs/specs/2026-10-01-v2-signed-
-- webhook.md). Additive only -- every existing none/oidc_jwt/matrix_event
-- row, and every existing channel instance, is unaffected; no backfill.
--
-- verification_config is TYPE-grain: the vendor shape shared by every
-- real-world install of that channel type. The iff-CHECK mirrors 0014's
-- own "required exactly when a condition holds" shape as one boolean-
-- equality CHECK rather than two one-directional ones.
ALTER TABLE channel_manifest ADD COLUMN verification_config JSONB;
ALTER TABLE channel_manifest DROP CONSTRAINT channel_manifest_verification_check;
ALTER TABLE channel_manifest ADD CONSTRAINT channel_manifest_verification_check
    CHECK (verification IN ('none','oidc_jwt','matrix_event','signed_webhook'));
ALTER TABLE channel_manifest ADD CONSTRAINT channel_manifest_verification_config_check
    CHECK ((verification = 'signed_webhook') = (verification_config IS NOT NULL));

-- verification_credential/verification_namespace are INSTANCE-grain: the
-- per-install signing secret (a destination-less broker Verify catalog
-- entry id) and the expected namespace value (e.g. a Slack team_id).
-- "Required iff this instance's type is signed_webhook" is enforced by
-- the coordinator (admin write path + ingest refusal), not a CHECK here
-- -- a CHECK cannot join against channel_manifest.
ALTER TABLE channel_instance ADD COLUMN verification_credential TEXT;
ALTER TABLE channel_instance ADD COLUMN verification_namespace TEXT;

-- One signing credential names at most one instance (V20): closes the
-- cross-instance replay hole by construction -- a captured, genuinely-
-- signed request can only ever verify against the one instance whose
-- config names that credential. Partial so every NULL (every non-
-- signed_webhook instance) is exempt.
CREATE UNIQUE INDEX channel_instance_verification_credential_idx
    ON channel_instance (verification_credential)
    WHERE verification_credential IS NOT NULL;
