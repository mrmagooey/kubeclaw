-- Per-instance OIDC override for oidc_jwt channels (#4): {issuer, audience, jwks_url}.
-- NULL means the instance uses the install-wide verifier.
ALTER TABLE channel_instance ADD COLUMN oidc JSONB;
