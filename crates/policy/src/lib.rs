//! KubeClaw v2 policy engine.
//!
//! Pure ceiling-rule arithmetic (spec §4.2) plus the SQL-backed engine that
//! loads grants and ceilings from Postgres and audits every decision.

mod context;
mod engine;
mod permission;
mod resource;
mod sql;

pub use context::DecisionContext;
pub use engine::{
    is_unsupported, require_auditing, AuthzRequest, CeilingEvaluation, CeilingReport, Decision,
    DryRun, Evaluation, Outcome, PolicyEngine, Unsupported,
};
pub use permission::{dominates, first_uncovered, Grant, PermissionSet, Verb, SUPERUSER};
pub use resource::ResourceRef;
pub use sql::{
    channel_trust, ChannelTrust, SqlPolicyEngine, ATTESTED_CEILING_ROLE, UNVERIFIED_CEILING_ROLE,
};
