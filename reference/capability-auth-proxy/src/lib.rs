//! Reference auth sidecar for KubeClaw capabilities (forgejo #115).
//!
//! Verifies KubeClaw's identity token, swaps `Authorization` for an upstream
//! credential read from a file, and forwards an allowlist of headers to an
//! unmodified MCP server. The `fixture` module is a TEST FIXTURE
//! only, not production code.
//!
//! See `docs/specs/2026-10-17-v2-capability-auth-proxy.md` and guide section 5k.

pub mod credential;
pub mod fixture;
pub mod headers;
pub mod proxy;
