//! The named cases, one module per area.

use crate::runner::Case;

pub mod connect;
pub mod dynamic;
pub mod errors;
pub mod headers;
pub mod observe;
pub mod path;
pub mod public;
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
    v.extend(headers::cases());
    v.extend(observe::cases());
    v
}
