-- Forgejo #18/#20: a channel manifest's `image` and `features` are
-- informational (no coordinator code spawns a channel image, and the
-- adapter's Register frame is the authoritative feature set), so neither is
-- required any more. `image` keeps its shape check whenever it IS present:
-- a NULL satisfies a CHECK, so the existing channel_manifest_image_check
-- (0018) already means "NULL, or a digest-pinned reference".
ALTER TABLE channel_manifest ALTER COLUMN image DROP NOT NULL;
ALTER TABLE channel_manifest ALTER COLUMN features DROP NOT NULL;
ALTER TABLE channel_manifest ALTER COLUMN features DROP DEFAULT;
