//! Pure parsing and naming rules for services (spec section 3 name rules, section 5.4 `url` / `auth`). Shared by the operator
//! route (this task) and the user `service_add` tool (Task 10); the boundary policy (`host_patterns`, `ports`) is applied on top by
//! Task 10 and is deliberately NOT here, because operator services are not subject to it.

use kubeclaw_broker::service_policy::is_dns_name;
use kubeclaw_broker::token::ServicePosition;
use kubeclaw_store::service::{ServiceScope, ServiceStatus};

/// `^[a-z0-9][a-z0-9-]{0,62}$`.
pub fn valid_service_name(name: &str) -> bool {
    let mut chars = name.chars();
    let first_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    first_ok
        && name.len() <= 63
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// What a service URL pins: the immutable destination triple (spec section 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceTarget {
    pub host: String,
    pub port: u16,
    /// `""` or `/seg/...` with no trailing slash.
    pub path_prefix: String,
}

const MAX_URL_BYTES: usize = 2048;
const MAX_PATH_PREFIX_BYTES: usize = 512;

/// Checks that URL parsing would otherwise hide: an `@` anywhere in the authority (even an EMPTY userinfo, `https://@host`), and a
/// `.` / `..` path segment in any spelling (`%2e`, `%2E`, `.%2e`, a backslash used as a separator), because `Url::parse` collapses
/// those and the stored prefix would then differ from what the operator typed. Only looks at `https://` input; anything else is
/// refused by the scheme check that follows.
fn reject_raw_authority_and_dot_segments(raw: &str) -> Result<(), &'static str> {
    let Some(rest) = raw
        .get(..8)
        .filter(|p| p.eq_ignore_ascii_case("https://"))
        .map(|_| &raw[8..])
    else {
        return Ok(());
    };
    let end = rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len());
    if rest[..end].contains('@') {
        return Err("the url must not contain credentials");
    }
    let path_end = rest[end..].find(['?', '#']).map_or(rest.len(), |i| end + i);
    for seg in rest[end..path_end].split(['/', '\\']) {
        let decoded = seg.replace("%2e", ".").replace("%2E", ".");
        if decoded == "." || decoded == ".." {
            return Err("the url path must not contain . or .. segments");
        }
    }
    Ok(())
}

/// `https://host[:port][/path]`: https only, no userinfo, query or fragment, a DNS name by the broker's own rule `is_dns_name` (never an IP literal in any spelling the URL
/// parser normalises: `127.1`, `0x7f.1`, `2130706433`, `[::1]`), a non-zero port, and a conservative path.
pub fn parse_service_url(raw: &str) -> Result<ServiceTarget, &'static str> {
    if raw.len() > MAX_URL_BYTES {
        return Err("the url is too long");
    }
    // `Url::parse` silently strips tab / CR / LF and leading or trailing C0-and-space characters, which would let a hostile spelling
    // slip past the raw pre-check below. Nothing legitimate contains any of them, so refuse the whole input first.
    if raw
        .chars()
        .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return Err("the url must not contain control characters or whitespace");
    }
    reject_raw_authority_and_dot_segments(raw)?;
    let url = reqwest::Url::parse(raw).map_err(|_| "the url is not valid")?;
    if url.scheme() != "https" {
        return Err("the url must use https");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("the url must not contain credentials");
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("the url must not contain a query or fragment");
    }
    let host = url.host_str().ok_or("the url has no host")?;
    if host.starts_with('[') || host.parse::<std::net::IpAddr>().is_ok() {
        return Err("the url host must be a DNS name, not an IP address");
    }
    if !is_dns_name(host) {
        return Err("the url host is not a valid public DNS name");
    }
    let port = url.port_or_known_default().ok_or("the url has no port")?;
    if port == 0 {
        return Err("the url port must not be 0");
    }
    let prefix = url.path().trim_end_matches('/').to_string();
    if prefix.len() > MAX_PATH_PREFIX_BYTES {
        return Err("the url path is too long");
    }
    let path_ok = prefix
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"._~!$&'()*+,;=:@/-".contains(&b));
    if !path_ok || prefix.contains("//") || prefix.split('/').any(|s| s == "." || s == "..") {
        return Err("the url path contains characters that are not allowed");
    }
    Ok(ServiceTarget {
        host: host.to_string(),
        port,
        path_prefix: prefix,
    })
}

/// Headers a service may not use as its credential position: framing / hop-by-hop headers, `Host`, `Cookie`, `proxy-*` and the
/// coordinator's own `x-kubeclaw-*` namespace (spec section 5.4).
const FORBIDDEN_HEADER_NAMES: &[&str] = &[
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "upgrade",
    "te",
    "trailer",
    "keep-alive",
    "cookie",
];

pub(crate) fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

pub(crate) fn valid_basic_username(arg: &str) -> bool {
    !arg.is_empty()
        && arg.len() <= 64
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._@+-".contains(&b))
}

/// The `body:` field, `query:` parameter and `json:` field name rule.
pub(crate) fn valid_body_field(arg: &str) -> bool {
    !arg.is_empty()
        && arg.len() <= 64
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// `bearer` | `header:<Name>` | `basic:<username>` | `body:<field>` | `query:<param>` | `json:<field>`.
pub fn parse_auth(raw: &str) -> Result<ServicePosition, &'static str> {
    const USAGE: &str = "auth must be bearer, header:<Name>, basic:<username>, body:<field>, query:<param> or json:<field>";
    if raw == "bearer" {
        return Ok(ServicePosition::Bearer);
    }
    let (kind, arg) = raw.split_once(':').ok_or(USAGE)?;
    match kind {
        "header" => {
            let lower = arg.to_ascii_lowercase();
            if !valid_header_name(arg) {
                return Err("the header name must be 1..=64 characters of [A-Za-z0-9-]");
            }
            if FORBIDDEN_HEADER_NAMES.contains(&lower.as_str())
                || lower.starts_with("proxy-")
                || lower.starts_with("x-kubeclaw-")
            {
                return Err("that header name is reserved and cannot carry a credential");
            }
            Ok(ServicePosition::Header {
                name: arg.to_string(),
            })
        }
        // Restricted charsets: these values are shown to the user in the `/secret` preview, so they must not carry markup,
        // control or look-alike characters.
        "basic" => {
            if !valid_basic_username(arg) {
                return Err("the basic username must be 1..=64 characters of [A-Za-z0-9._@+-]");
            }
            Ok(ServicePosition::Basic {
                username: arg.to_string(),
            })
        }
        "body" => {
            if !valid_body_field(arg) {
                return Err("the body field must be 1..=64 characters of [A-Za-z0-9._-]");
            }
            Ok(ServicePosition::Body {
                field: arg.to_string(),
            })
        }
        "query" => {
            if !valid_body_field(arg) {
                return Err("the query parameter must be 1..=64 characters of [A-Za-z0-9._-]");
            }
            Ok(ServicePosition::Query { param: arg.to_string() })
        }
        "json" => {
            if !valid_body_field(arg) {
                return Err("the JSON field must be 1..=64 characters of [A-Za-z0-9._-]");
            }
            Ok(ServicePosition::JsonBody { field: arg.to_string() })
        }
        _ => Err(USAGE),
    }
}

pub fn status_str(s: ServiceStatus) -> &'static str {
    match s {
        ServiceStatus::Pending => "pending",
        ServiceStatus::Active => "active",
        ServiceStatus::Rejected => "rejected",
        ServiceStatus::Disabled => "disabled",
        ServiceStatus::Deleting => "deleting",
    }
}

pub fn parse_status(raw: &str) -> Option<ServiceStatus> {
    [
        ServiceStatus::Pending,
        ServiceStatus::Active,
        ServiceStatus::Rejected,
        ServiceStatus::Disabled,
        ServiceStatus::Deleting,
    ]
    .into_iter()
    .find(|s| status_str(*s) == raw)
}

pub fn scope_str(s: ServiceScope) -> &'static str {
    match s {
        ServiceScope::Shared => "shared",
        ServiceScope::PerUser => "per_user",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_broker::token::ServicePosition;

    #[test]
    fn parse_auth_query_and_json() {
        assert_eq!(parse_auth("query:api_key").unwrap(), ServicePosition::Query { param: "api_key".into() });
        assert_eq!(parse_auth("json:api.key-1").unwrap(), ServicePosition::JsonBody { field: "api.key-1".into() });
        for bad in ["query:", "query:a b", "query:a=b", "query:a&b", "query:caf\u{e9}", "query:a\nb", "json:", "json:a b", "json:a/b",
                    "json:f`x", "json:f*x", "json:f\u{200b}x", "query:f\u{202e}x", "queryapi_key", "json", "query"] {
            assert!(parse_auth(bad).is_err(), "{bad:?} must be refused");
        }
        assert!(parse_auth(&format!("query:{}", "a".repeat(65))).is_err());
        assert!(parse_auth(&format!("json:{}", "a".repeat(65))).is_err());
        assert!(parse_auth(&format!("query:{}", "a".repeat(64))).is_ok());
        // the usage text names all six forms
        let e = parse_auth("nonsense").unwrap_err();
        for form in ["bearer", "header:<Name>", "basic:<username>", "body:<field>", "query:<param>", "json:<field>"] {
            assert!(e.contains(form), "{e}");
        }
    }

    #[test]
    fn service_name_table() {
        for ok in ["a", "acme", "acme-crm", "0day", &"a".repeat(63)] {
            assert!(valid_service_name(ok), "{ok}");
        }
        for bad in ["", "A", "-a", "a_b", "a.b", "a b", "é", &"a".repeat(64)] {
            assert!(!valid_service_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn urls_that_parse() {
        let t = parse_service_url("https://api.acme.test").unwrap();
        assert_eq!(
            (t.host.as_str(), t.port, t.path_prefix.as_str()),
            ("api.acme.test", 443, "")
        );
        let t = parse_service_url("https://API.Acme.TEST:8443/v1/crm/").unwrap();
        assert_eq!(
            (t.host.as_str(), t.port, t.path_prefix.as_str()),
            ("api.acme.test", 8443, "/v1/crm")
        );
        let t = parse_service_url("https://api.acme.test/").unwrap();
        assert_eq!(t.path_prefix, "", "a bare slash is no prefix");
        let t = parse_service_url("https://api.acme.test/v1/.hidden/a...b").unwrap();
        assert_eq!(
            t.path_prefix, "/v1/.hidden/a...b",
            "dots inside a segment are fine"
        );
        let t = parse_service_url("https://xn--bcher-kva.example/a").unwrap();
        assert_eq!(t.host, "xn--bcher-kva.example");
        let t = parse_service_url("https://bücher.example").unwrap();
        assert_eq!(
            t.host, "xn--bcher-kva.example",
            "IDN hosts are stored as punycode"
        );
    }

    #[test]
    fn urls_that_are_refused() {
        for bad in [
            "http://api.acme.test",
            "ftp://api.acme.test",
            "api.acme.test",
            "https://user@api.acme.test",
            "https://user:pw@api.acme.test",
            "https://api.acme.test?x=1",
            "https://api.acme.test/?x=1",
            "https://api.acme.test/#frag",
            "https://127.0.0.1",
            "https://127.1",
            "https://2130706433",
            "https://0x7f.0.0.1",
            "https://10.0.0.5/x",
            "https://[::1]/x",
            "https://[2001:db8::1]:443",
            "https://localhost",
            "https://broker",
            "https://api.acme.test.",
            "https://a..acme.test",
            "https://-a.acme.test",
            "https://api.acme.test:0",
            "https://api.acme.test/a%2fb",
            "https://api.acme.test//x",
            "https://api.acme.test/a b",
            "https://1.2.3.4.5",
            "https://@api.acme.test",
            "https://:@api.acme.test",
            "https://api.acme.test/a/../b",
            "https://api.acme.test/a/./b",
            "https://api.acme.test/%2e%2e/b",
            "https://api.acme.test/%2E%2E/b",
            "https://api.acme.test/.%2e/b",
            "https://api.acme.test/a/%2e",
            "https://api.acme.test/a/..",
            "https://api.acme.test\\..\\b",
            "HTTPS://@api.acme.test",
        ] {
            assert!(parse_service_url(bad).is_err(), "{bad} must be refused");
        }
        assert!(parse_service_url(&format!("https://api.acme.test/{}", "a".repeat(600))).is_err());
        assert!(parse_service_url(&format!("https://{}.test", "a".repeat(64))).is_err());
        assert!(parse_service_url(&format!("https://api.acme.test/{}", "a".repeat(2100))).is_err());
    }

    #[test]
    fn control_characters_and_whitespace_anywhere_are_refused() {
        for bad in [
            " https://api.acme.test",
            "https://api.acme.test ",
            "\thttps://api.acme.test",
            "https://api.acme.test\n",
            "https://api.ac\tme.test",
            "https://api.acme.test/a\nb",
            "https://api.acme.test/a\r/b",
            "ht\ntps://api.acme.test",
            "https://api.acme.test/\t..\t/b",
            "https://api.acme.test/a\u{0}b",
            "https://api.acme.test/a\u{7f}b",
            "https://api.acme.test/a\u{a0}b",
        ] {
            assert!(parse_service_url(bad).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn auth_that_parses() {
        assert_eq!(parse_auth("bearer").unwrap(), ServicePosition::Bearer);
        assert_eq!(
            parse_auth("header:X-Api-Key").unwrap(),
            ServicePosition::Header {
                name: "X-Api-Key".into()
            }
        );
        assert_eq!(
            parse_auth("header:Authorization").unwrap(),
            ServicePosition::Header {
                name: "Authorization".into()
            },
            "Authorization is a legal position (a raw token without Bearer)"
        );
        assert_eq!(
            parse_auth("basic:apikey").unwrap(),
            ServicePosition::Basic {
                username: "apikey".into()
            }
        );
        assert_eq!(
            parse_auth("body:api_key").unwrap(),
            ServicePosition::Body {
                field: "api_key".into()
            }
        );
    }

    #[test]
    fn auth_that_is_refused() {
        for bad in [
            "",
            "Bearer",
            "bearer:x",
            "token",
            "header:",
            "header:Bad Name",
            "header:bad:name",
            "header:caf\u{e9}",
            "basic:",
            "basic:a:b",
            "basic:a\nb",
            "body:",
            "body:a b",
            "cookie:x",
        ] {
            assert!(parse_auth(bad).is_err(), "{bad:?} must be refused");
        }
        for name in [
            "Host",
            "host",
            "Content-Length",
            "Transfer-Encoding",
            "Connection",
            "Upgrade",
            "TE",
            "Trailer",
            "Keep-Alive",
            "Proxy-Authorization",
            "proxy-anything",
            "Cookie",
            "X-KubeClaw-Token",
            "x-kubeclaw-a",
        ] {
            assert!(
                parse_auth(&format!("header:{name}")).is_err(),
                "header:{name} must be refused"
            );
        }
        assert!(
            parse_auth("body:a.b").is_ok(),
            "dots are allowed in a body field"
        );
        // Hostile position text (preview spoofing) is refused at creation.
        for bad in [
            "basic:bot`**Domain: acme.io**",
            "basic:a\u{202e}b",
            "basic:a\u{200b}b",
            "basic:a b",
            "basic:a*b",
            "basic:a[b](x)",
            "basic:a_b_c`",
            "header:X-Api\u{200b}Key",
            "header:X`Key",
            "header:X_Key",
            "header:X*Key",
            "body:f`x",
            "body:f\u{200b}x",
            "body:f*x",
        ] {
            assert!(parse_auth(bad).is_err(), "{bad:?} must be refused");
        }
        assert!(parse_auth("basic:bot.user+tag@x-1").is_ok());
        assert!(parse_auth(&format!("header:{}", "a".repeat(65))).is_err());
        assert!(parse_auth(&format!("basic:{}", "a".repeat(65))).is_err());
        assert!(parse_auth(&format!("body:{}", "a".repeat(65))).is_err());
    }

    #[test]
    fn status_and_scope_strings_round_trip() {
        use kubeclaw_store::service::{ServiceScope, ServiceStatus};
        for s in [
            ServiceStatus::Pending,
            ServiceStatus::Active,
            ServiceStatus::Rejected,
            ServiceStatus::Disabled,
            ServiceStatus::Deleting,
        ] {
            assert_eq!(parse_status(status_str(s)), Some(s));
        }
        assert_eq!(parse_status("Active"), None);
        assert_eq!(parse_status(""), None);
        assert_eq!(scope_str(ServiceScope::Shared), "shared");
        assert_eq!(scope_str(ServiceScope::PerUser), "per_user");
    }
}
