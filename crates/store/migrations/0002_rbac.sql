-- crates/store/migrations/0002_rbac.sql
CREATE TABLE role (
    id   UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    name TEXT NOT NULL UNIQUE
);

-- Deliberately NO effect/polarity column. The design (spec §4.2) has no
-- deny primitive: a grant only ever adds capability, and the sole
-- restriction mechanism is a channel's ceiling (role_binding to a
-- channel_instance, intersected in application logic, not here). Adding an
-- 'effect' column later would silently reopen a feature the design
-- explicitly rejected -- see role_permission_has_no_effect_column above.
CREATE TABLE role_permission (
    role_id  UUID NOT NULL REFERENCES role(id) ON DELETE CASCADE,
    verb     TEXT NOT NULL CHECK (verb IN ('invoke', 'read', 'admin')),
    resource TEXT NOT NULL,
    PRIMARY KEY (role_id, verb, resource)
);

-- subject_id is polymorphic (a user id, a group id, or a channel_instance
-- id) depending on subject_kind, so it cannot carry a single SQL foreign
-- key. It is TEXT (UUIDs are cast to text for user/group) and referential
-- integrity across the three cases is enforced by application code in the
-- PolicyEngine task, not by the database.
CREATE TABLE role_binding (
    id           UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    role_id      UUID NOT NULL REFERENCES role(id) ON DELETE CASCADE,
    subject_kind TEXT NOT NULL CHECK (subject_kind IN ('user', 'group', 'channel_instance')),
    subject_id   TEXT NOT NULL
);

CREATE INDEX role_binding_subject_idx ON role_binding(subject_kind, subject_id);
