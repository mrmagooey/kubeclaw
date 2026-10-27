-- Per-tool declared uid/gid and /dev/shm size (docs/specs/2026-10-27-v2-tool-pod-small.md M1, M7).
-- All nullable with no default: metadata-only. NULL run_as = 65532:65532; NULL shm_mib = the runtime default (no volume).
ALTER TABLE tool_manifest
    ADD COLUMN run_as_uid INTEGER NULL,
    ADD COLUMN run_as_gid INTEGER NULL,
    ADD COLUMN shm_mib INTEGER NULL,
    ADD CONSTRAINT tool_manifest_run_as_both_or_neither CHECK ((run_as_uid IS NULL) = (run_as_gid IS NULL)),
    ADD CONSTRAINT tool_manifest_run_as_uid_range CHECK (run_as_uid BETWEEN 1 AND 2147483647),
    ADD CONSTRAINT tool_manifest_run_as_gid_range CHECK (run_as_gid BETWEEN 1 AND 2147483647),
    ADD CONSTRAINT tool_manifest_shm_mib_range CHECK (shm_mib BETWEEN 1 AND 65536);
