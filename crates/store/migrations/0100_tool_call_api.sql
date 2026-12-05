-- crates/store/migrations/0100_tool_call_api.sql
-- docs/specs/2026-12-05-v2-tool-call-api.md section 5: a tool scope on an admin API key. NULL = an ordinary key (unchanged). A non-NULL
-- scope makes the key a TOOL-CALL key: it authenticates only the `/v1/tool-calls` routes, and only for the tools it names (the user's
-- grants and the API channel's ceiling still apply). 1 to 64 names; never combined with `approvals` (a key that could both call a gated
-- tool and approve the call would defeat the approval).
ALTER TABLE admin_api_key ADD COLUMN tool_scope TEXT[];
ALTER TABLE admin_api_key ADD CONSTRAINT admin_api_key_tool_scope_check
    CHECK (tool_scope IS NULL OR (cardinality(tool_scope) BETWEEN 1 AND 64 AND NOT approvals));
