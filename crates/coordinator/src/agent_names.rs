//! Name validators shared by the admin API and the turn (neither layer may import the other's).

/// A lower-case slug as the registry stores them: `^[a-z0-9]+(_[a-z0-9]+)*$`, at most 61 characters (64 minus `__` and a one-character tool name).
fn slug(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 61
        && name.split('_').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
}

/// An agent profile name: the `agent_profile.name` CHECK. Also the turn's admission gate: a name that fails it cannot be a profile and is
/// refused as not available without an audit row for a resource that is not a name.
pub(crate) fn valid_agent_profile_name(name: &str) -> bool {
    slug(name)
}

/// A plausible capability name: the manifest charset plus the rules of `admin::validation::capability_name_errors` (no `__`, no leading or
/// trailing `_`, at most 61 characters), which together are exactly `slug`.
pub(crate) fn valid_capability_name(name: &str) -> bool {
    slug(name)
}
