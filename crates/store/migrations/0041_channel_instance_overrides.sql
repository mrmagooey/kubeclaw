-- Forgejo #5: optional per-instance override of the install-wide
-- unverified-ceiling / attested-ceiling cap role. NULL falls back to the
-- install-wide role. RESTRICT (the default): a role that an instance names
-- cannot be deleted out from under it.
ALTER TABLE channel_instance
    ADD COLUMN ceiling_role TEXT REFERENCES role(name);
