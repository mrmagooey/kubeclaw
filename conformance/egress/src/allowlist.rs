//! Per-case, per-plane divergence allow-list (spec 6.3). Empty for `rust`.

use crate::runner::Case;

pub const KNOWN_PLANES: [&str; 2] = ["rust", "envoy"];

/// A case a plane is allowed to skip, with the recorded reason.
pub struct Divergence {
    pub plane: &'static str,
    pub case: &'static str,
    pub reason: &'static str,
}

pub const DIVERGENCES: &[Divergence] = &[];

pub fn divergence<'a>(list: &'a [Divergence], plane: &str, case: &str) -> Option<&'a Divergence> {
    list.iter().find(|d| d.plane == plane && d.case == case)
}

/// Every entry must name a known plane, an existing case and carry a reason.
pub fn check_allowlist(list: &[Divergence], cases: &[Case], planes: &[&str]) -> Result<(), String> {
    for d in list {
        if !planes.contains(&d.plane) {
            return Err(format!(
                "allow-list entry for case '{}' names unknown plane '{}'",
                d.case, d.plane
            ));
        }
        if !cases.iter().any(|c| c.name == d.case) {
            return Err(format!(
                "allow-list entry names unknown case '{}' (plane '{}')",
                d.case, d.plane
            ));
        }
        if d.reason.trim().is_empty() {
            return Err(format!(
                "allow-list entry '{}' for plane '{}' has an empty reason",
                d.case, d.plane
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn divergence_matches_plane_and_case() {
        let list = [Divergence {
            plane: "envoy",
            case: "a",
            reason: "r",
        }];
        assert!(divergence(&list, "envoy", "a").is_some());
        assert!(divergence(&list, "rust", "a").is_none());
        assert!(divergence(&list, "envoy", "b").is_none());
    }
}
