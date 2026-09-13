//! KubeClaw v2 policy engine.
//!
//! Pure, dependency-free ceiling-rule arithmetic (spec §4.2). No database,
//! no I/O, no async runtime — the SQL-backed engine that loads grants and
//! ceilings from Postgres is a separate, later task and lives elsewhere.

mod permission;
mod resource;

pub use permission::{Grant, PermissionSet, Verb};
pub use resource::ResourceRef;
