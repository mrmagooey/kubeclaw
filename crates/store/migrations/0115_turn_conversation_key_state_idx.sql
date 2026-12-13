-- The key lookups of the conversation slot statements (HA R7): `state IN ('running', 'queued')` matches neither partial index of 0114,
-- so without this they walk `turn_unfinished_lease` (every unfinished row) or the whole table, and the conversation delete reads every
-- state of a key. One plain index serves all three.
CREATE INDEX turn_conversation_key_state_idx ON turn (channel_instance_id, conversation_ref, state);
