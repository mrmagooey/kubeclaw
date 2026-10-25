//! The boundary policy for user-added services (docs/specs/2026-10-10-v2-secret-backends.md section 4.4). The same file
//! (ConfigMap `kubeclaw-service-policy`, mounted at `KUBECLAW_SERVICE_POLICY_PATH`) is parsed by the broker, which
//! refuses a user-owned descriptor the policy does not admit, and by the coordinator, which refuses to create one.
//! Operator services are NOT subject to `host_patterns` (they are operator-trusted).

use std::path::Path;

use serde::Deserialize;

fn default_ports() -> Vec<u16> {
    vec![443]
}

fn default_max() -> u32 {
    20
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServicePolicy {
    /// Required, non-empty. A pattern is `*` (any public host: documented as making the broker an open HTTPS egress for
    /// granted users), `*.<name>` (one or more whole labels on the left edge) or an exact DNS name.
    pub host_patterns: Vec<String>,
    #[serde(default = "default_ports")]
    pub ports: Vec<u16>,
    #[serde(default = "default_max")]
    pub max_services_per_user: u32,
    /// Private/shared CIDRs the dynamic deny-list does NOT apply to (default none). Their relationship to the
    /// non-overridable ranges is validated by the broker at startup (Task 5), not here.
    #[serde(default)]
    pub allow_private_cidrs: Vec<ipnet::Ipv4Net>,
}

/// The one host rule every dynamic-service host (operator and user) must pass. True for a lower-case DNS name: at most
/// 253 bytes; AT LEAST TWO dot-separated labels of 1-63 characters from `[a-z0-9-]` that neither start nor end with `-`;
/// and a last label that starts with a letter. The last-label rule makes every IP literal in any notation a non-name
/// (`1.2.3.4`, `127.1`, `0x7f.1`, `0177.0.0.1`: the last label is numeric; `2130706433`, `0x7f000001`: a single label). No trailing dot, no wildcard, no userinfo/port/path. Single-label names such as
/// `localhost` are refused by design.
pub fn is_dns_name(s: &str) -> bool {
    if s.is_empty() || s.len() > 253 {
        return false;
    }
    let mut labels = 0usize;
    let mut last: &[u8] = b"";
    for label in s.split('.') {
        let b = label.as_bytes();
        if b.is_empty() || b.len() > 63 || b[0] == b'-' || b[b.len() - 1] == b'-' {
            return false;
        }
        if !b
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        {
            return false;
        }
        labels += 1;
        last = b;
    }
    labels >= 2 && last[0].is_ascii_lowercase()
}

pub(crate) fn validate_pattern(p: &str) -> Result<(), String> {
    if p == "*" {
        return Ok(());
    }
    let body = p.strip_prefix("*.").unwrap_or(p);
    if body.contains('*') {
        return Err(format!(
            "host pattern '{p}': `*` is only allowed as the whole pattern or as the whole leftmost label (`*.example.com`)"
        ));
    }
    if !is_dns_name(body) {
        return Err(format!(
            "host pattern '{p}' is not a lower-case DNS name (IP literals, schemes, paths and ports are not allowed)"
        ));
    }
    Ok(())
}

/// `host` ends with `suffix` AND the character before that suffix is a dot with at least one label in front of it.
fn matches_wildcard(host: &str, suffix: &str) -> bool {
    match host.strip_suffix(suffix) {
        Some(head) => head.len() > 1 && head.ends_with('.'),
        None => false,
    }
}

/// True for a plain lower-case DNS name that any of `patterns` admits (`*`, `*.suffix` on a label boundary, or an exact
/// name). The one glob implementation shared by the dynamic boundary policy and the catalog `public` arm; `host` is
/// compared case-insensitively and anything that is not a DNS name (IP literal, trailing dot, userinfo, port, path) is
/// refused even under `*`.
pub(crate) fn host_matches_patterns(patterns: &[String], host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    if !is_dns_name(&host) {
        return false;
    }
    patterns.iter().any(|p| {
        if p == "*" {
            true
        } else if let Some(suffix) = p.strip_prefix("*.") {
            matches_wildcard(&host, suffix)
        } else {
            host == *p
        }
    })
}

impl ServicePolicy {
    /// Reads and validates the policy file. Every failure names the path; there is no fallback policy.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("reading service policy at {}: {e}", path.display()))?;
        Self::from_json(&raw)
            .map_err(|e| anyhow::anyhow!("service policy at {}: {e}", path.display()))
    }

    pub fn from_json(raw: &str) -> anyhow::Result<Self> {
        let mut policy: ServicePolicy = serde_json::from_str(raw)?;
        if policy.host_patterns.is_empty() {
            anyhow::bail!("host_patterns must list at least one pattern");
        }
        for p in &mut policy.host_patterns {
            *p = p.trim().to_ascii_lowercase();
            validate_pattern(p).map_err(anyhow::Error::msg)?;
        }
        if policy.ports.is_empty() || policy.ports.contains(&0) {
            anyhow::bail!("ports must be a non-empty list of ports in 1..=65535");
        }
        if policy.max_services_per_user == 0 {
            anyhow::bail!("max_services_per_user must be at least 1 (remove the policy file to disable user services)");
        }
        Ok(policy)
    }

    /// Whether `host` (case-insensitive) is admitted. Anything that is not a plain DNS name (empty, IP literal,
    /// trailing dot, userinfo, port, path) is refused even under the pattern `*`.
    pub fn admits_host(&self, host: &str) -> bool {
        host_matches_patterns(&self.host_patterns, host)
    }

    pub fn admits_port(&self, port: u16) -> bool {
        self.ports.contains(&port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(patterns: &[&str]) -> ServicePolicy {
        ServicePolicy::from_json(&serde_json::json!({ "host_patterns": patterns }).to_string())
            .unwrap()
    }

    #[test]
    fn glob_suffix_must_be_on_a_label_boundary() {
        let p = policy(&["*.example.com"]);
        assert!(p.admits_host("api.example.com"));
        assert!(p.admits_host("a.b.example.com"));
        assert!(!p.admits_host("example.com"), "bare apex");
        assert!(!p.admits_host("evilexample.com"), "suffix without a dot");
        assert!(
            !p.admits_host("api.example.com.evil.io"),
            "suffix not at the right edge"
        );
        assert!(!p.admits_host(".example.com"), "empty label");
        assert!(!p.admits_host("xexample.com"));
    }

    #[test]
    fn exact_patterns_match_exactly_and_case_insensitively() {
        let p = policy(&["API.Acme.io"]);
        assert!(p.admits_host("api.acme.io"));
        assert!(p.admits_host("API.ACME.IO"));
        assert!(!p.admits_host("x.api.acme.io"));
        assert!(!p.admits_host("acme.io"));
    }

    #[test]
    fn the_bare_star_admits_any_dns_name_but_never_an_ip_literal_or_garbage() {
        let p = policy(&["*"]);
        assert!(p.admits_host("anything.example.org"));
        assert!(
            !p.admits_host("localhost"),
            "a single label is never a dynamic-service host"
        );
        for bad in [
            "",
            "10.0.0.1",
            "127.1",
            "1.2.3.4",
            "2130706433",
            "0x7f000001",
            "0x7f.1",
            "0177.0.0.1",
            "a.1x",
            "localhost",
            "example.com.",
            "a b.com",
            "user@example.com",
            "example.com:443",
            "example.com/x",
            "-a.com",
            "a-.com",
            "a..com",
            "[::1]",
            "*.example.com",
        ] {
            assert!(!p.admits_host(bad), "{bad:?} must be refused");
        }
    }

    #[test]
    fn is_dns_name_bounds() {
        assert!(!is_dns_name("a"), "needs at least two labels");
        assert!(is_dns_name("a.b"));
        assert!(!is_dns_name("a.1b"), "last label starts with a letter");
        assert!(is_dns_name(&format!("{}.com", "a".repeat(63))));
        assert!(!is_dns_name(&format!("{}.com", "a".repeat(64))));
        assert!(!is_dns_name(&format!("{}.com", "a.".repeat(130))));
        assert!(!is_dns_name("UPPER.com"), "callers lower-case first");
        assert!(is_dns_name("xn--bcher-kva.example"));
        assert!(
            !is_dns_name("a.123"),
            "an all-digit last label is never a hostname"
        );
    }

    #[test]
    fn patterns_are_normalised_and_validated_at_load() {
        let p = policy(&["  *.Example.COM "]);
        assert_eq!(p.host_patterns, vec!["*.example.com".to_string()]);
        for bad in [
            "*.",
            "**",
            "a.*.com",
            "*a.com",
            "https://a.com",
            "a.com:443",
            "1.2.3.4",
            "",
        ] {
            let json = serde_json::json!({ "host_patterns": [bad] }).to_string();
            assert!(ServicePolicy::from_json(&json).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn host_matches_patterns_table() {
        let pats = |p: &[&str]| p.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let glob = pats(&["*.example.org"]);
        assert!(host_matches_patterns(&glob, "a.example.org"));
        assert!(host_matches_patterns(&glob, "a.b.example.org"));
        assert!(
            !host_matches_patterns(&glob, "example.org"),
            "the bare suffix is not under its own glob"
        );
        assert!(
            !host_matches_patterns(&glob, "badexample.org"),
            "the suffix must sit on a label boundary"
        );
        assert!(
            host_matches_patterns(&pats(&["exact.name"]), "EXACT.name"),
            "case-insensitive"
        );
        assert!(!host_matches_patterns(&pats(&["exact.name"]), "other.name"));
        assert!(host_matches_patterns(&pats(&["*"]), "anything.example.net"));
        assert!(
            !host_matches_patterns(&pats(&["*"]), "127.0.0.1"),
            "an IP literal is never a name, even under *"
        );
        assert!(
            !host_matches_patterns(&pats(&["*"]), "localhost"),
            "single-label names are refused by design"
        );
        assert!(
            !host_matches_patterns(&[], "a.example.org"),
            "no pattern admits nothing"
        );
    }

    #[test]
    fn validate_pattern_is_reachable_crate_wide_and_keeps_its_texts() {
        assert!(
            validate_pattern("*").is_ok(),
            "a bare * is valid HERE; catalog entries refuse it before calling this"
        );
        assert!(validate_pattern("*.example.org").is_ok());
        assert!(validate_pattern("Example.org")
            .unwrap_err()
            .contains("lower-case DNS name"));
        assert!(validate_pattern("a.*.org")
            .unwrap_err()
            .contains("whole leftmost label"));
    }
}
