-- crates/store/migrations/0107_managed_volume_class_created_idx.sql
-- `GET /admin/volumes/:name/instances` pages `managed_volume` by keyset `(created_at, id) > cursor` within one `class`
-- (`volume::instances_page`). (class, created_at, id) serves the equality and the ordered keyset as one index range scan.
CREATE INDEX managed_volume_class_created_idx ON managed_volume (class, created_at, id);
