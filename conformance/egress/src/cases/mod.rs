//! The named cases, one module per area.

use crate::runner::Case;

pub mod codec;
pub mod connect;
pub mod dynamic;
pub mod envoy;
pub mod envoy_caps;
pub mod errors;
pub mod headers;
pub mod observe;
pub mod path;
pub mod public;
pub mod scope;
pub mod websocket;

/// Every case of every area.
pub fn all() -> Vec<Case> {
    let mut v = Vec::new();
    v.extend(path::cases());
    v.extend(public::cases());
    v.extend(dynamic::cases());
    v.extend(connect::cases());
    v.extend(websocket::cases());
    v.extend(errors::cases());
    v.extend(codec::cases());
    v.extend(envoy::cases());
    v.extend(envoy_caps::cases());
    v.extend(headers::cases());
    v.extend(observe::cases());
    v.extend(scope::cases());
    v
}

/// The cases that pin today's Rust behaviour where it differs from the spec (each holds a `SPEC-DELTA` assertion and
/// nothing else spec-dependent). A plane whose behaviour matches the spec either matches them or lists them on the
/// allow-list with a reason. Every case named `*_today_*` is here and the reverse (checked in `tests/allowlist.rs`).
pub const TODAY_CASES: &[&str] = &[
    "websocket_today_101_carries_date",
    "websocket_today_cluster_local_loopback_dialled",
    "observe_today_public_dns_denied_not_counted",
    "dynamic_today_without_policy_403_not_404",
    "headers_today_dot_segment_removed",
    "headers_today_static_proxy_authorization_forwarded",
    "headers_today_dynamic_proxy_authorization_forwarded",
    "headers_today_verify_unknown_entry_401",
];

/// The source of every case module, for the `SPEC-DELTA` check.
pub const SOURCES: &[&str] = &[
    include_str!("codec.rs"),
    include_str!("connect.rs"),
    include_str!("dynamic.rs"),
    include_str!("envoy.rs"),
    include_str!("errors.rs"),
    include_str!("headers.rs"),
    include_str!("observe.rs"),
    include_str!("path.rs"),
    include_str!("public.rs"),
    include_str!("scope.rs"),
    include_str!("websocket.rs"),
];
