//! The routes of the table that have no declaration yet. Cycle G part 2 declares the `/admin/*` routes and empties this list;
//! `tests/openapi.rs` pins that the list is exactly the undeclared routes, so a declared route must leave it and an undeclared one
//! cannot hide. A `/v1/*` route is never listed. (Regenerate with `cargo test -p kubeclaw-coordinator --test openapi print_pending --
//! --ignored --nocapture`.)

pub const PENDING: &[(&str, &str)] = &[
    ("GET", "/admin/volumes"),
    ("GET", "/admin/volumes/orphans"),
    ("POST", "/admin/volumes/orphans/release"),
    ("PUT", "/admin/volumes/orphans"),
    ("DELETE", "/admin/volumes/orphans"),
    ("PUT", "/admin/volumes/:name"),
    ("GET", "/admin/volumes/:name"),
    ("DELETE", "/admin/volumes/:name"),
    ("GET", "/admin/volumes/:name/instances"),
    ("DELETE", "/admin/volumes/:name/instances"),
    ("DELETE", "/admin/volumes/:name/instances/:id"),
    ("GET", "/admin/channel-instances"),
    ("PUT", "/admin/channel-instances/:id"),
    ("GET", "/admin/channel-instances/:id"),
    ("DELETE", "/admin/channel-instances/:id"),
    ("POST", "/admin/channel-instances/:id/credential"),
    ("POST", "/admin/channel-tokens"),
    ("PUT", "/admin/quota"),
    ("GET", "/admin/quota"),
    ("GET", "/admin/quota/:subject_kind/:subject/:kind"),
    ("DELETE", "/admin/quota/:subject_kind/:subject/:kind"),
    ("PUT", "/admin/usage/budgets"),
    ("GET", "/admin/usage/budgets"),
    (
        "GET",
        "/admin/usage/budgets/:subject_kind/:subject/:metric/:period",
    ),
    (
        "DELETE",
        "/admin/usage/budgets/:subject_kind/:subject/:metric/:period",
    ),
    ("GET", "/admin/usage"),
    ("GET", "/admin/usage/calls"),
    ("GET", "/admin/conversations"),
    ("GET", "/admin/conversations/:id"),
    ("DELETE", "/admin/conversations/:id"),
    ("PUT", "/admin/conversations/:id/owner"),
    ("PUT", "/admin/conversations/:id/hold"),
    ("GET", "/admin/retention/conversations/preview"),
    ("GET", "/admin/audit/authz"),
    ("GET", "/admin/audit/authz/export"),
];
