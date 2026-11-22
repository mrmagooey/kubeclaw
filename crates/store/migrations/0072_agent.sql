-- crates/store/migrations/0072_agent.sql
--
-- Subagents (docs/specs/2026-11-21-v2-subagents.md sections 4.2 and 4.7, Q11, Q20): agent profiles, agent runs, the
-- `agent_run` quota kind, the `agent` task source, and the audit lineage column.

CREATE TABLE agent_profile (
    name                     TEXT PRIMARY KEY
                             CHECK (name ~ '^[a-z0-9]+(_[a-z0-9]+)*$' AND char_length(name) <= 61),
    -- Shown to the model: no Unicode Cc control character and no line/paragraph separator (the task description rule).
    description              TEXT NOT NULL
                             CHECK (char_length(description) BETWEEN 1 AND 300
                                    AND btrim(description) <> ''
                                    AND description !~ '[\x01-\x1f\x7f-\x9f\u2028\u2029]'),
    system_prompt            TEXT NOT NULL CHECK (char_length(system_prompt) BETWEEN 1 AND 32000),
    -- NULL = the coordinator model.
    model                    TEXT,
    -- Exact visible tool names, "*", or "<cap>__*".
    tools                    JSONB NOT NULL DEFAULT '[]'
                             CHECK (jsonb_typeof(tools) = 'array' AND jsonb_array_length(tools) <= 128),
    max_iterations           INTEGER NOT NULL DEFAULT 10 CHECK (max_iterations BETWEEN 1 AND 25),
    -- NULL = the coordinator's KUBECLAW_MAX_OUTPUT_TOKENS (the upper bound is checked by the admin route).
    max_output_tokens        INTEGER CHECK (max_output_tokens >= 1),
    timeout_seconds          INTEGER NOT NULL DEFAULT 300 CHECK (timeout_seconds BETWEEN 10 AND 600),
    default_deadline_seconds INTEGER NOT NULL DEFAULT 3600 CHECK (default_deadline_seconds BETWEEN 30 AND 86400),
    modes                    TEXT NOT NULL DEFAULT 'both' CHECK (modes IN ('foreground', 'background', 'both')),
    updated_at               TIMESTAMPTZ NOT NULL DEFAULT now()
);

INSERT INTO agent_profile (name, description, system_prompt, tools)
VALUES ('general',
        'General-purpose research agent with every tool you can use.',
        'Complete the task you are given using the tools available, then reply with a concise report of what you found, citing sources.',
        '["*"]');

-- `profile` is deliberately not a foreign key: a run keeps its snapshot after its profile is edited or deleted.
CREATE TABLE agent_run (
    id                 UUID PRIMARY KEY,
    profile            TEXT NOT NULL,
    mode               TEXT NOT NULL CHECK (mode IN ('foreground', 'background')),
    principal          UUID NOT NULL REFERENCES "user"(id) ON DELETE CASCADE,
    conversation_id    UUID NOT NULL REFERENCES conversation(id) ON DELETE CASCADE,
    -- No foreign key to channel_instance (0029 precedent).
    channel_instance_id TEXT NOT NULL,
    conversation_ref   TEXT NOT NULL,
    parent_turn_id     TEXT NOT NULL,
    parent_tool_use_id TEXT NOT NULL,
    task_id            UUID REFERENCES task(id) ON DELETE SET NULL,
    status             TEXT NOT NULL DEFAULT 'running'
                       CHECK (status IN ('pending', 'running', 'completed', 'max_iterations', 'context_exhausted',
                                         'timed_out', 'cancelled', 'failed')),
    profile_snapshot   JSONB NOT NULL,
    effective_tools    JSONB NOT NULL DEFAULT '[]',
    model              TEXT,
    task_text          TEXT NOT NULL,
    iterations         INTEGER NOT NULL DEFAULT 0,
    tool_calls         INTEGER NOT NULL DEFAULT 0,
    model_calls        INTEGER NOT NULL DEFAULT 0,
    input_tokens       BIGINT NOT NULL DEFAULT 0,
    output_tokens      BIGINT NOT NULL DEFAULT 0,
    result_preview     TEXT NOT NULL DEFAULT '' CHECK (char_length(result_preview) <= 2000),
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    started_at         TIMESTAMPTZ,
    ended_at           TIMESTAMPTZ
);

CREATE INDEX agent_run_principal_created_idx ON agent_run (principal, created_at DESC, id DESC);
CREATE INDEX agent_run_created_idx ON agent_run (created_at DESC, id DESC);
CREATE INDEX agent_run_active_idx ON agent_run (status) WHERE status IN ('pending', 'running');
-- Back the FK actions (conversation ON DELETE CASCADE, task ON DELETE SET NULL), as 0029 does for task.
CREATE INDEX agent_run_conversation_idx ON agent_run (conversation_id);
CREATE INDEX agent_run_task_idx ON agent_run (task_id) WHERE task_id IS NOT NULL;

-- Lineage only. NOT a foreign key: audit rows outlive runs, and a run's deletion neither cascades nor blocks.
ALTER TABLE authz_audit ADD COLUMN agent_run_id UUID;

-- Q11: the agent_run quota kind, widened exactly as 0057 widened it. No bucket is seeded.
ALTER TABLE quota_bucket DROP CONSTRAINT quota_bucket_kind_check;
ALTER TABLE quota_bucket ADD CONSTRAINT quota_bucket_kind_check CHECK (kind IN
  ('llm_turn','tool_invocation','schedule_create','schedule_fire','llm_call','embedding_call',
   'task_create','attachment_fetch','agent_run'));

-- Controller ruling R1: the `agent` task source (a background subagent run is a task).
ALTER TABLE task DROP CONSTRAINT task_source_check;
ALTER TABLE task ADD CONSTRAINT task_source_check CHECK (source IN ('capability', 'job', 'agent'));

-- Task 6 (background runs), spec Q22. R1: `task_source_check` above already admits 'agent'.
--
-- 1. The 0062 cancel trigger function (itself the 0030 definition plus the group_id clear), with the audit `via` CASE gaining the
--    agent arm: the TOOL for a job row, `agent:<profile>` for an agent row, the CAPABILITY otherwise (`task::via_label`).
CREATE OR REPLACE FUNCTION cancel_tasks_of_conversation() RETURNS trigger AS $$
BEGIN
  WITH upd AS (
    UPDATE task SET status = 'cancelled', ended_at = now(),
                    cancelled_by = 'system:conversation_deleted',
                    cancel_reason = 'conversation_deleted',
                    group_id = NULL
     WHERE conversation_id = OLD.id AND status = 'running'
     RETURNING id, capability, source)
  INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via)
  SELECT NULL::uuid, 'invoke', 'task:' || id::text, 'allow',
         'task cancelled by system: conversation_deleted',
         CASE WHEN source = 'job' THEN 'tool:' WHEN source = 'agent' THEN 'agent:' ELSE 'capability:' END || capability FROM upd;
  RETURN OLD;
END $$ LANGUAGE plpgsql;

-- 2. Key space: an agent row's key is always agent:<uuid> (as job:<uuid> for a job), and a NEW capability row may not use either
--    reserved prefix. The second is NOT VALID like its 0030 original (an upgrade never fails on a legacy row; new rows are checked).
ALTER TABLE task ADD CONSTRAINT task_agent_key_shape CHECK (
    source <> 'agent'
    OR (external_id = 'agent:' || id::text AND external_key = 'agent:' || id::text));
ALTER TABLE task DROP CONSTRAINT task_capability_key_not_reserved;
ALTER TABLE task ADD CONSTRAINT task_capability_key_not_reserved CHECK (
    source <> 'capability' OR external_key !~ '^(job|agent):') NOT VALID;
