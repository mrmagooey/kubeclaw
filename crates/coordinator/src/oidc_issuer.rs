//! Issuer comparison for the channel OIDC override: two spellings of the same issuer must compare equal.

/// Normalises an issuer URL for comparison: the scheme and host are lower-cased, a default port
/// (`:443` for https, `:80` for http) is dropped, and one trailing `/` is removed. The path, query
/// and everything else are kept verbatim. Input without a `scheme://` prefix is only trimmed of
/// one trailing `/` and lower-cased up to the first `/`.
pub fn normalise_issuer(issuer: &str) -> String {
    let (scheme, rest) = match issuer.split_once("://") {
        Some((s, r)) => (s.to_ascii_lowercase(), Some(r)),
        None => (String::new(), None),
    };
    let body = rest.unwrap_or(issuer);
    let (authority, tail) = match body.find(['/', '?', '#']) {
        Some(i) => body.split_at(i),
        None => (body, ""),
    };
    let mut authority = authority.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "https" => Some(":443"),
        "http" => Some(":80"),
        _ => None,
    };
    if let Some(p) = default_port {
        if authority.ends_with(p) {
            authority.truncate(authority.len() - p.len());
        }
    }
    let mut out = String::new();
    if rest.is_some() {
        out.push_str(&scheme);
        out.push_str("://");
    }
    out.push_str(&authority);
    out.push_str(tail);
    if out.ends_with('/') {
        out.pop();
    }
    out
}

/// The key two issuer spellings are compared by in the override rules. Stronger than [`normalise_issuer`]: the whole key is
/// lower-cased, everything from the first `?` or `#` is cut, a trailing `.` on the host, an empty port and a default port are
/// dropped, and every trailing `/` is stripped. Two issuers with equal keys name the same provider for the purpose of the
/// reserved and shared-issuer checks.
pub fn issuer_compare_key(issuer: &str) -> String {
    let lower = issuer.to_ascii_lowercase();
    let cut = lower
        .find(['?', '#'])
        .map_or(lower.as_str(), |i| &lower[..i]);
    let (scheme, body) = match cut.split_once("://") {
        Some((s, r)) => (Some(s), r),
        None => (None, cut),
    };
    let (authority, path) = match body.find('/') {
        Some(i) => body.split_at(i),
        None => (body, ""),
    };
    // Split the port off the end of the authority (an IPv6 literal ends in `]`, a port follows the last `:` after it).
    let (host, port) = match authority.rfind(':') {
        Some(i) if !authority[i..].contains(']') => (&authority[..i], &authority[i + 1..]),
        _ => (authority, ""),
    };
    let host = host.trim_end_matches('.');
    let default_port = match scheme {
        Some("https") => "443",
        Some("http") => "80",
        _ => "",
    };
    let mut out = String::new();
    if let Some(s) = scheme {
        out.push_str(s);
        out.push_str("://");
    }
    out.push_str(host);
    if !port.is_empty() && port != default_port {
        out.push(':');
        out.push_str(port);
    }
    out.push_str(path.trim_end_matches('/'));
    out
}

/// The comparison keys of the issuers the install reserves, always two entries: the channel OIDC issuer, then the admin login
/// issuer, each the empty string when not configured (an override issuer is never empty, so an empty entry matches nothing). A
/// shorter list, as test fixtures carry, reads as nothing reserved.
pub fn reserved_issuers(install: Option<&str>, admin: Option<&str>) -> Vec<String> {
    [install, admin]
        .into_iter()
        .map(|i| i.map(issuer_compare_key).unwrap_or_default())
        .collect()
}

/// Why an override issuer is refused. The first three carry the metric `reason`; `Malformed` carries the exact 400 text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssuerProblem {
    /// Not an acceptable issuer URL (the text says why).
    Malformed(&'static str),
    /// Names the install's channel OIDC issuer.
    InstallIssuer,
    /// Names the admin login issuer.
    AdminIssuer,
    /// Names another channel instance's override issuer.
    SharedIssuer,
}

impl IssuerProblem {
    /// The `reason` label of `kubeclaw_channel_oidc_override_refused_total`.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Malformed(_) => "malformed_issuer",
            Self::InstallIssuer => "install_issuer",
            Self::AdminIssuer => "admin_issuer",
            Self::SharedIssuer => "shared_issuer",
        }
    }

    /// The exact text of the 400 `invalid_oidc` refusal.
    pub fn text(&self) -> &'static str {
        match self {
            Self::Malformed(t) => t,
            Self::InstallIssuer => "the issuer is the install's own OIDC issuer; an instance override must name a different identity provider",
            Self::AdminIssuer => "the issuer is the admin login issuer; an instance override must name a different identity provider",
            Self::SharedIssuer => "the issuer is already used by another channel instance's override",
        }
    }
}

const NOT_ABSOLUTE: &str = "oidc.issuer must be an absolute https (or http) URL with a host";
const HAS_PERCENT: &str = "oidc.issuer must not contain percent-encoding";
const HAS_USERINFO: &str = "oidc.issuer must not contain userinfo";
const HAS_QUERY: &str = "oidc.issuer must not carry a query or a fragment";
const NON_ASCII_HOST: &str = "oidc.issuer must have an ASCII host";

/// The shape rule for an override issuer: an absolute `https://` URL (`http://` too, as the jwks URL allows) with an ASCII host and
/// no percent-encoding, userinfo, query or fragment. Anything that could be read two ways is refused rather than normalised.
pub fn issuer_shape_problem(issuer: &str) -> Option<IssuerProblem> {
    let bad = |t| Some(IssuerProblem::Malformed(t));
    let Some((scheme, rest)) = issuer.split_once("://") else {
        return bad(NOT_ABSOLUTE);
    };
    let authority = rest.find(['/', '?', '#']).map_or(rest, |i| &rest[..i]);
    if !(scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
        || authority.is_empty()
        || issuer.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return bad(NOT_ABSOLUTE);
    }
    if issuer.contains('%') {
        return bad(HAS_PERCENT);
    }
    if authority.contains('@') {
        return bad(HAS_USERINFO);
    }
    if issuer.contains(['?', '#']) {
        return bad(HAS_QUERY);
    }
    if !authority.is_ascii() {
        return bad(NON_ASCII_HOST);
    }
    None
}

/// The full override rule: the shape, then the two install issuers, then the issuers of other instances' overrides. `reserved` is
/// [`reserved_issuers`] (install first, then admin); `others` are the other instances' stored override issuers, as stored.
pub fn override_issuer_problem(
    issuer: &str,
    reserved: &[String],
    others: &[String],
) -> Option<IssuerProblem> {
    if let Some(p) = issuer_shape_problem(issuer) {
        return Some(p);
    }
    let key = issuer_compare_key(issuer);
    let reserved_at = |i: usize| reserved.get(i).is_some_and(|r| !r.is_empty() && *r == key);
    if reserved_at(0) {
        return Some(IssuerProblem::InstallIssuer);
    }
    if reserved_at(1) {
        return Some(IssuerProblem::AdminIssuer);
    }
    if others.iter().any(|o| issuer_compare_key(o) == key) {
        return Some(IssuerProblem::SharedIssuer);
    }
    None
}

static REFUSED: kubeclaw_metrics::CounterVec = kubeclaw_metrics::CounterVec::new(
    "kubeclaw_channel_oidc_override_refused_total",
    "Channel instance OIDC overrides refused, by reason (install_issuer, admin_issuer, shared_issuer, malformed_issuer) and where (put, verify).",
    &["reason", "where"],
);

/// Counts one refused override.
pub fn record_refused(problem: &IssuerProblem, place: &'static str) {
    REFUSED.add(&[problem.reason(), place], 1);
}

/// Renders the family with every reason and place present.
pub fn render(out: &mut String) {
    for reason in [
        "install_issuer",
        "admin_issuer",
        "shared_issuer",
        "malformed_issuer",
    ] {
        for place in ["put", "verify"] {
            REFUSED.with(&[reason, place]);
        }
    }
    REFUSED.render(out);
}

/// The refusal count of one (reason, where), read back from the rendered family.
#[cfg(test)]
pub(crate) fn refused_count(reason: &str, place: &str) -> u64 {
    let mut out = String::new();
    render(&mut out);
    let prefix = format!(
        "kubeclaw_channel_oidc_override_refused_total{{reason=\"{reason}\",where=\"{place}\"}} "
    );
    out.lines()
        .find_map(|l| l.strip_prefix(&prefix))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issuer_normalisation_table() {
        for (input, want) in [
            ("https://idp.example.com", "https://idp.example.com"),
            ("https://idp.example.com/", "https://idp.example.com"),
            ("HTTPS://IDP.Example.COM/", "https://idp.example.com"),
            ("https://idp.example.com:443/", "https://idp.example.com"),
            ("http://idp.example.com:80", "http://idp.example.com"),
            (
                "https://idp.example.com:8443/",
                "https://idp.example.com:8443",
            ),
            (
                "https://idp.example.com/Realm/A/",
                "https://idp.example.com/Realm/A",
            ),
            ("https://idp.example.com//", "https://idp.example.com/"),
            (
                "https://IDP.example.com:443/Tenant",
                "https://idp.example.com/Tenant",
            ),
            ("idp.example.com/", "idp.example.com"),
            ("", ""),
        ] {
            assert_eq!(normalise_issuer(input), want, "{input}");
        }
    }

    #[test]
    fn issuer_compare_key_table() {
        for (input, want) in [
            ("https://idp.example", "https://idp.example"),
            ("HTTPS://Idp.Example:443//", "https://idp.example"),
            ("https://idp.example.:443/", "https://idp.example"),
            ("https://idp.example:/", "https://idp.example"),
            ("https://idp.example:8443/", "https://idp.example:8443"),
            ("http://idp.example:80", "http://idp.example"),
            ("https://idp.example:80", "https://idp.example:80"),
            (
                "https://IDP.example/Realm/A///",
                "https://idp.example/realm/a",
            ),
            ("https://idp.example/a?x=1", "https://idp.example/a"),
            ("https://idp.example#frag", "https://idp.example"),
            ("https://idp.example/?q", "https://idp.example"),
            ("https://[::1]:443/", "https://[::1]"),
            ("https://[::1]/", "https://[::1]"),
        ] {
            assert_eq!(issuer_compare_key(input), want, "{input}");
        }
    }

    #[test]
    fn override_issuer_shape_table() {
        for (input, want) in [
            ("https://idp.example", None),
            ("https://idp.example:8443/realm/a", None),
            ("HTTPS://IDP.example/", None),
            ("http://idp.example", None),
            ("idp.example", Some(NOT_ABSOLUTE)),
            ("", Some(NOT_ABSOLUTE)),
            ("/relative", Some(NOT_ABSOLUTE)),
            ("ftp://idp.example", Some(NOT_ABSOLUTE)),
            ("file:///etc/passwd", Some(NOT_ABSOLUTE)),
            ("https://", Some(NOT_ABSOLUTE)),
            ("https:///path", Some(NOT_ABSOLUTE)),
            ("https://idp.example/a b", Some(NOT_ABSOLUTE)),
            ("https://idp.example/%2e", Some(HAS_PERCENT)),
            ("https://idp%2eexample", Some(HAS_PERCENT)),
            ("https://user@idp.example", Some(HAS_USERINFO)),
            ("https://idp.example@evil.example", Some(HAS_USERINFO)),
            ("https://idp.example?x=1", Some(HAS_QUERY)),
            ("https://idp.example/a#f", Some(HAS_QUERY)),
            ("https://idp.ex\u{e4}mple", Some(NON_ASCII_HOST)),
            ("https://\u{438}dp.example", Some(NON_ASCII_HOST)),
        ] {
            let got = issuer_shape_problem(input).map(|p| p.text());
            assert_eq!(got, want, "{input}");
        }
    }

    #[test]
    fn override_issuer_equal_to_install_or_admin_issuer_is_refused() {
        let reserved =
            reserved_issuers(Some("https://idp.example"), Some("https://admin.example/"));
        for (input, want) in [
            ("https://idp.example", Some(IssuerProblem::InstallIssuer)),
            (
                "HTTPS://Idp.Example:443//",
                Some(IssuerProblem::InstallIssuer),
            ),
            ("https://idp.example./", Some(IssuerProblem::InstallIssuer)),
            ("https://admin.example", Some(IssuerProblem::AdminIssuer)),
            (
                "https://ADMIN.example:443/",
                Some(IssuerProblem::AdminIssuer),
            ),
            ("https://other.example", None),
            ("https://idp.example/tenant", None),
            ("https://idp.example:8443", None),
        ] {
            assert_eq!(
                override_issuer_problem(input, &reserved, &[]),
                want,
                "{input}"
            );
        }
        // Nothing reserved: nothing refused; a short list reads as nothing reserved.
        assert_eq!(
            override_issuer_problem("https://idp.example", &reserved_issuers(None, None), &[]),
            None
        );
        assert_eq!(
            override_issuer_problem("https://idp.example", &[], &[]),
            None
        );
        // Only the admin issuer configured: it is still the admin issuer, not the install one.
        let only_admin = reserved_issuers(None, Some("https://admin.example"));
        assert_eq!(
            override_issuer_problem("https://admin.example/", &only_admin, &[]),
            Some(IssuerProblem::AdminIssuer)
        );
    }

    #[test]
    fn override_issuer_of_another_instance_is_refused() {
        let others = vec![
            "https://Other.example/".to_string(),
            "https://x.example/a".to_string(),
        ];
        assert_eq!(
            override_issuer_problem("https://other.example:443", &[], &others),
            Some(IssuerProblem::SharedIssuer)
        );
        assert_eq!(
            override_issuer_problem("https://x.example/a/", &[], &others),
            Some(IssuerProblem::SharedIssuer)
        );
        assert_eq!(
            override_issuer_problem("https://x.example", &[], &others),
            None
        );
        assert_eq!(
            override_issuer_problem("https://mine.example", &[], &others),
            None
        );
    }

    #[test]
    fn reserved_issuers_are_positional_and_keyed() {
        assert_eq!(
            reserved_issuers(None, None),
            vec![String::new(), String::new()]
        );
        assert_eq!(
            reserved_issuers(Some("HTTPS://A.example:443//"), Some("https://b.example")),
            vec![
                "https://a.example".to_string(),
                "https://b.example".to_string()
            ]
        );
        assert_eq!(reserved_issuers(None, Some("https://b.example"))[0], "");
    }
}
