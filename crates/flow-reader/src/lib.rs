//! The Hubble flow reader (docs/specs/2026-12-09-v2-egress-visibility.md V11-V13): a per-node process that reads Cilium Hubble's
//! drop flows from the agent's Unix socket and reports the policy-denied egress of KubeClaw pods to the coordinator as egress
//! events (`source: cni`).
//!
//! * [`hubble`]: the generated Observer client, the Unix-socket dial and the reconnect loop (backoff, never a tight crash loop).
//! * [`select`]: which flows count (R4) and the `ip:port` they name.
//! * [`window`]: the 10 s per-(pod, destination) aggregation with the leading-edge flush and the per-node cap (R2).
//! * [`attribution`]: pod -> workload from the pod's annotation or label, through a small TTL cache (R5).
//! * [`post`]: the wire body and the retrying POST to `POST /v1/egress-events`.
//! * [`metrics`]: the Prometheus families.

pub mod attribution;
pub mod config;
pub mod hubble;
pub mod intake;
pub mod metrics;
pub mod post;
pub mod select;
pub mod window;
