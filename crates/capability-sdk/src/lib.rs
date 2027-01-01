//! SDK for KubeClaw capabilities: verify the identity token the coordinator sends with every call, and type the hook
//! arguments and results.
//!
//! A capability is an MCP server the coordinator calls with an `Authorization: Bearer <identity token>` header. The token
//! is an EdDSA JWT signed by the broker; this crate verifies it, fail-closed, against the broker's public keys
//! (`GET /keys`).
//!
//! | Feature | Adds |
//! |---------|------|
//! | (none)  | claims types, `VerifyingKeyRing` (verification, JWKS), `bearer_token`, the typed `hooks` |
//! | `fetch` | `KeyClient`: fetches `/keys` over HTTP (10 s timeout, 1 MiB cap) and refreshes, single-flight and rate limited, on an unknown key id |
//! | `gateway` | `TaskDelegation` (mints and refreshes a task delegation), `AgentRuns` (start, wait for, list and cancel background agent runs under that task) and `Tasks` (get, extend, list and cancel a capability's own tasks) and `Notices` (send a notice to a user who switched notices on), with the typed `GatewayError`; implies `fetch` |
//! | `mint`  | `KeyRing`, a signing key ring: authors do not need this (only the broker signs tokens in production); the capability conformance harness and tests use it |
//!
//! # Verifying a call
//!
//! ```
//! # #[cfg(feature = "mint")] {
//! use std::time::Duration;
//! use kubeclaw_capability_sdk::{bearer_token, KeyRing};
//!
//! // In production the broker signs and the capability only holds the public keys it fetched from `/keys`.
//! let broker = KeyRing::generate("k1");
//! let keys = broker.verifying_only();
//! let header = format!(
//!     "Bearer {}",
//!     broker.mint_identity("principal-1", "instance", "conversation", "my-capability", Duration::from_secs(60))?
//! );
//!
//! let token = bearer_token(&header).expect("a Bearer authorization header");
//! let claims = keys.verify_identity(token, "my-capability")?;
//! assert_eq!(claims.principal, "principal-1");
//! // A token minted for another capability is refused.
//! assert!(keys.verify_identity(token, "someone-else").is_err());
//! # }
//! # Ok::<(), anyhow::Error>(())
//! ```
//!
//! `verify_identity` accepts any `purpose`; a capability that serves hooks fences the purposes itself, with
//! `verify_call` (no purpose), `verify_probe`, `verify_lifecycle` and `verify_task_event`. Every verifier returns a typed,
//! `#[non_exhaustive]` [`VerifyError`] (its `Display` texts are the stable rejection messages). `KeyClient` (feature `fetch`)
//! mirrors them: `verify_with_refresh` is the strict tool-call verifier (`verify_call`), `verify_purpose_with_refresh` takes a
//! [`Purpose`], and `verify_any_purpose_with_refresh` is the explicit, unsafe-for-tool-calls any-purpose variant.
//!
//! # Versioning
//!
//! One tag versions every published KubeClaw artifact. While the version is `0.x`, an additive change is a patch release and
//! anything that removes or changes a public Rust item (a type, function, field, trait, feature name, or an MSRV raise) bumps
//! the minor; items marked `#[doc(hidden)]` are not public API. The token claims and the hook types follow the same rule on a
//! best-effort basis. See the channel adapter guide, section 17.

#![warn(missing_docs)]

mod claims;
pub mod hooks;
mod verify;

#[cfg(feature = "fetch")]
mod fetch;
#[cfg(feature = "gateway")]
mod gateway;
#[cfg(feature = "mint")]
mod keyring;

#[doc(hidden)]
pub use claims::IdentityTokenClaims;
pub use claims::{
    GroupClaim, IdentityClaims, PrincipalClaims, LIFECYCLE_PURPOSE, LIFECYCLE_SUBJECT,
    PROBE_PURPOSE, PROBE_SUBJECT, TASK_EVENT_PURPOSE, TYP_IDENTITY,
};
#[cfg(feature = "fetch")]
pub use fetch::{
    KeyClient, DEFAULT_FETCH_TIMEOUT, DEFAULT_MIN_REFRESH_INTERVAL, MAX_KEYS_BODY_BYTES,
};
#[cfg(feature = "gateway")]
pub use gateway::{
    AgentRuns, Cancelled, GatewayError, ListRuns, ListTasks, Notice, NoticeStatus, Notices,
    LastApproval, ParentTaskRef, RunPage, RunView, StartRun, Started, TaskDelegation, TaskPage, TaskState, Tasks,
    MAX_GATEWAY_BODY_BYTES, MAX_RUN_WAIT,
};
#[cfg(feature = "mint")]
pub use keyring::KeyRing;
pub use verify::{bearer_token, Purpose, VerifyError, VerifyingKeyRing};
