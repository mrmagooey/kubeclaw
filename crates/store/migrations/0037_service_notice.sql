-- crates/store/migrations/0037_service_notice.sql
--
-- Secret backends spec 5.6: one coordinator-authored notice per admin approve/reject of a PENDING dynamic service, delivered to the
-- service's origin conversation. Durable so that it survives an offline adapter and a coordinator restart; claimed (deleted)
-- exactly once by the worker (secrets::notice). Depends on `service` (0034).

CREATE TABLE service_notice (
    service_id UUID PRIMARY KEY REFERENCES service(id) ON DELETE CASCADE,
    outcome    TEXT NOT NULL CHECK (outcome IN ('approved','rejected')),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
