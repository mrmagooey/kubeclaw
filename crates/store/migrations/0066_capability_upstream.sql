-- docs/specs/2026-11-09-v2-capability-upstream.md section 3: a capability may reach its MCP server through the broker,
-- which stamps the server's own credential. NULL (every existing row) = the coordinator dials `endpoint` directly.
ALTER TABLE capability_manifest ADD COLUMN upstream JSONB NULL;
COMMENT ON COLUMN capability_manifest.upstream IS '{"credential": "<broker catalog Host entry id>"} or NULL; NULL = direct dial with the KubeClaw identity token';
