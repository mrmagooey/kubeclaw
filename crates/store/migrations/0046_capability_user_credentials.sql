-- Forgejo #118: the operator per_user service TEMPLATES a capability may spend per user, on every model-visible call
-- (docs/specs/2026-10-18-v2-capability-user-credentials.md section 3). Empty = none: every existing row keeps today's
-- behaviour. Names are not foreign keys: a template may be created after the capability that names it (as for `credentials`).
ALTER TABLE capability_manifest ADD COLUMN user_credentials TEXT[] NOT NULL DEFAULT '{}';
COMMENT ON COLUMN capability_manifest.user_credentials IS 'operator per_user service template names resolved per user for each tools/call';
