//! The named cases, one module per area.

use crate::runner::Case;

pub mod path;
pub mod public;

/// Every case of every area.
pub fn all() -> Vec<Case> {
    let mut v = Vec::new();
    v.extend(path::cases());
    v.extend(public::cases());
    v
}
