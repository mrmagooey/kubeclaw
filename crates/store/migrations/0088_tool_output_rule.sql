-- Tool output rules (docs/specs/2026-11-29-v2-tool-output-rules.md 6.1) and the store-time filter marker on task results.
CREATE TABLE tool_output_rule (
    name          TEXT PRIMARY KEY CHECK (name ~ '^[a-z0-9_-]{1,64}$'),
    matcher_kind  TEXT NOT NULL CHECK (matcher_kind IN ('literal', 'regex')),
    matcher_value TEXT NOT NULL CHECK (octet_length(matcher_value) BETWEEN 1 AND 1024),
    action        TEXT NOT NULL CHECK (action IN ('redact', 'withhold')),
    tools         TEXT[] NOT NULL CHECK (cardinality(tools) BETWEEN 1 AND 64),
    label         TEXT NULL CHECK (label ~ '^[A-Za-z0-9 _-]{1,40}$'),
    rich          TEXT NOT NULL DEFAULT 'keep' CHECK (rich IN ('keep', 'drop')),
    enabled       BOOLEAN NOT NULL DEFAULT true,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);

ALTER TABLE task
    ADD COLUMN result_filtered TEXT NOT NULL DEFAULT 'none'
    CHECK (result_filtered IN ('none', 'redacted', 'withheld'));
