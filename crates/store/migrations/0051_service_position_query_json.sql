-- Spec docs/specs/2026-10-21-v2-credential-positions.md: a user service may place its credential in a URL query
-- parameter (`query`) or a JSON body field (`json_body`); widen the position whitelist from 0034 to match the broker's
-- `ServicePosition`.
ALTER TABLE service DROP CONSTRAINT service_position_check;
ALTER TABLE service ADD CONSTRAINT service_position_check CHECK (
    jsonb_typeof(position) = 'object'
    AND position ->> 'type' IN ('bearer', 'header', 'basic', 'body', 'query', 'json_body')
);
