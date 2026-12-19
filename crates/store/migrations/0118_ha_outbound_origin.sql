-- The session a stored frame must be delivered on (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D16, fix wave A of R9).
--
-- A turn that arrived on one adapter session is answered on that session (single mode pins it, #54). `origin_session` names the
-- `channel_session.session_id` the turn arrived on; NULL for unsolicited work (schedules, notices) and for a turn with no pin. It has no
-- foreign key: the row of a session that ended (or whose replica died) is gone or not alive, and the frame then goes to the instance's
-- current session. The effective target of a row is computed at read time: the origin session when its row exists and its replica is
-- alive, else the alive session with the highest `attach_seq`.

ALTER TABLE channel_outbound ADD COLUMN origin_session uuid;
