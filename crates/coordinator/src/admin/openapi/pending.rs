//! The routes of the table that have no declaration yet. Cycle G part 2 declares the `/admin/*` routes and empties this list;
//! `tests/openapi.rs` pins that the list is exactly the undeclared routes, so a declared route must leave it and an undeclared one
//! cannot hide. A `/v1/*` route is never listed. (Regenerate with `cargo test -p kubeclaw-coordinator --test openapi print_pending --
//! --ignored --nocapture`.)

pub const PENDING: &[(&str, &str)] = &[];
