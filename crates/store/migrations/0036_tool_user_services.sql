-- docs/specs/2026-10-10-v2-secret-backends.md section 5.1: a tool manifest may declare `user_services: true` -- the tool's own input
-- schema has a string param `service`, and at dispatch the coordinator resolves that name among the caller's own services (and
-- templates the tool does not already name). A column, not part of `uses` (a non-empty `uses` makes the coordinator mint a gateway
-- delegation for the tool, which this flag must not do).
ALTER TABLE tool_manifest ADD COLUMN user_services BOOLEAN NOT NULL DEFAULT false;
