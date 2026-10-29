-- docs/specs/2026-10-28-v2-attachment-handles.md A16: the attachment_fetch quota kind, widened exactly as 0007, 0025, 0028 and
-- 0029 widened it. No bucket is seeded: a named principal without a bucket is unrestricted, the anonymous principal fails closed.
ALTER TABLE quota_bucket DROP CONSTRAINT quota_bucket_kind_check;
ALTER TABLE quota_bucket ADD CONSTRAINT quota_bucket_kind_check CHECK (kind IN
  ('llm_turn','tool_invocation','schedule_create','schedule_fire','llm_call','embedding_call',
   'task_create','attachment_fetch'));
