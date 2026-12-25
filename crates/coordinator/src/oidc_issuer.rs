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

/// The normalised issuers the install reserves: the channel OIDC issuer and the admin login issuer,
/// when configured. An override must never name one of these.
pub fn reserved_issuers(install: Option<&str>, admin: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = [install, admin]
        .into_iter()
        .flatten()
        .map(normalise_issuer)
        .collect();
    out.dedup();
    out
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
    fn reserved_issuers_are_normalised_and_skip_unset() {
        assert!(reserved_issuers(None, None).is_empty());
        assert_eq!(
            reserved_issuers(Some("HTTPS://A.example/"), Some("https://b.example")),
            vec![
                "https://a.example".to_string(),
                "https://b.example".to_string()
            ]
        );
        assert_eq!(
            reserved_issuers(Some("https://a.example/"), Some("https://A.example")).len(),
            1
        );
    }
}
