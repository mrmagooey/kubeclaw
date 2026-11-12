-- G4 gateway embeddings (docs/specs/2026-10-05-v2-gateway-embeddings.md §3.7).
-- Widens the quota_bucket kind CHECK exactly as 0007 and 0025 did, and gives
-- every EXISTING service principal the default embedding_call bucket (a named
-- principal without a bucket is unrestricted; mint/rotate only ensures the
-- bucket on the NEXT call). Defaults mirror llm_call: capacity 60, refill 60/h.
-- Locking: the DROP/ADD CONSTRAINT pair takes a brief ACCESS EXCLUSIVE lock on quota_bucket and
-- ADD re-validates every row (a small table); quota admission waits for it, nothing else does.
ALTER TABLE quota_bucket DROP CONSTRAINT quota_bucket_kind_check;
ALTER TABLE quota_bucket ADD CONSTRAINT quota_bucket_kind_check CHECK (kind IN
  ('llm_turn','tool_invocation','schedule_create','schedule_fire','llm_call','embedding_call'));
INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second)
SELECT id, 'embedding_call', 60, 60, 60.0 / 3600 FROM "user" WHERE kind = 'service'
ON CONFLICT DO NOTHING;
