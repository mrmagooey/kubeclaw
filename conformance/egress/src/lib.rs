//! The KubeClaw egress contract as named, plane-agnostic cases, a `DataPlane` harness trait and the in-process Rust
//! broker as its first implementation. See `README.md`.

pub mod allowlist;
pub mod cases;
pub mod client;
pub mod contract;
pub mod fixtures;
pub mod plane;
pub mod planes;
pub mod runner;
pub mod upstream;

pub use allowlist::{check_allowlist, divergence, Divergence, DIVERGENCES, KNOWN_PLANES};
pub use fixtures::{local_ip, slug, Fixtures};
pub use plane::{serial, DataPlane, DataPlaneSignal, EgressEvent, Observe, PlaneHandle, WAIT};
pub use planes::rust::RustPlane;
pub use planes::stub::AcceptAllPlane;
pub use runner::{run_area, Area, Case, CaseFn, Report, Scope};
