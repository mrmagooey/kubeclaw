-- docs/specs/2026-10-29-v2-small-interface-items.md C3: the blob size CHECK of 0021 (5 MiB) becomes the hard maximum of the
-- opt-in large attachment tier (64 MiB). The coordinator enforces the configured limit; the database enforces the hard one.
-- Column constraint auto-named blob_size_check by 0021; blob_bytes_check (size = octet_length(bytes)) is untouched.
ALTER TABLE blob DROP CONSTRAINT blob_size_check;
ALTER TABLE blob ADD CONSTRAINT blob_size_check CHECK (size > 0 AND size <= 67108864);
