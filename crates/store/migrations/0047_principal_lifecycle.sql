-- Forgejo #99: principal lifecycle hooks (docs/specs/2026-10-18-v2-principal-lifecycle-hooks.md section 4).
-- `erased_at` is set once, by the first complete erase; it makes an erased user un-re-enableable and de-duplicates the
-- `erased` event. The outbox is written in the SAME transaction as the state change. No foreign keys: the user row is a
-- tombstone that stays, and a deleted capability's rows are given up by the worker.
ALTER TABLE "user" ADD COLUMN erased_at TIMESTAMPTZ NULL;

CREATE TABLE principal_lifecycle_outbox (
    id              BIGSERIAL PRIMARY KEY,
    event_id        UUID        NOT NULL,
    principal       UUID        NOT NULL,
    event           TEXT        NOT NULL CHECK (event IN ('disabled','enabled','erased')),
    capability      TEXT        NOT NULL,
    occurred_at     TIMESTAMPTZ NOT NULL,
    attempts        INTEGER     NOT NULL DEFAULT 0,
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    leased_until    TIMESTAMPTZ NULL,
    delivered_at    TIMESTAMPTZ NULL,
    gave_up_at      TIMESTAMPTZ NULL,
    last_error      TEXT        NULL,
    UNIQUE (event_id, capability)
);
CREATE INDEX principal_lifecycle_outbox_pending
    ON principal_lifecycle_outbox (next_attempt_at)
    WHERE delivered_at IS NULL AND gave_up_at IS NULL;
CREATE INDEX principal_lifecycle_outbox_order
    ON principal_lifecycle_outbox (principal, capability, id)
    WHERE delivered_at IS NULL AND gave_up_at IS NULL;
