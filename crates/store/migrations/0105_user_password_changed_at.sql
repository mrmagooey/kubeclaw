-- crates/store/migrations/0105_user_password_changed_at.sql
-- docs/reviews/2026-12-06-rbac-review-triage.md F4: setting a user's password ends every login session issued before it. The admin
-- listener refuses a session whose issue time is before the later of `status_changed_at` and this column (same database clock).
-- NULL: the password was never set through `rbac::set_password` since this migration (no session is refused on its account).
ALTER TABLE "user" ADD COLUMN password_changed_at TIMESTAMPTZ;
