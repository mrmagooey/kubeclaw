-- crates/store/migrations/0017_summary_retained_ids.sql
--
-- Findings retention (docs/specs/2026-09-24-v2-m2d-findings.md, F14): the
-- ids of rows a compaction elided (render-capped), so `read_message` can
-- still retrieve them once the row that named them in a marker has itself
-- been folded into a summary and is no longer sent to the model verbatim.
ALTER TABLE conversation_summary
    ADD COLUMN retained_message_ids BIGINT[] NOT NULL DEFAULT '{}';
