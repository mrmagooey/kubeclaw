//! The named cases, one module per area.

use crate::runner::Case;

pub mod path;

/// Every case of every area.
pub fn all() -> Vec<Case> {
    let mut v = Vec::new();
    v.extend(path::cases());
    v
}
