//! The per-task target scope document: types, validation, canonical form and
//! destination-host canonicalisation (docs/specs/2026-12-24-v2-task-target-scope.md
//! TS1 to TS3, TS18). Pure: no I/O. The store only ever sees the canonical JSON.

use std::fmt;
use std::sync::Arc;

use ipnet::IpNet;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const MAX_TARGETS: usize = 16;
const MAX_PORT_ENTRIES: usize = 8;
const MAX_SCOPE_RULES: usize = 32;
const MAX_CANONICAL_BYTES: usize = 2048;
const MAX_HOST_BYTES: usize = 253;
const DEFAULT_PORTS: [u16; 2] = [80, 443];

/// A scope validation failure. `Display` is the spec text WITHOUT the
/// `target_scope_invalid: ` prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeError(pub(crate) String);

impl fmt::Display for ScopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ScopeError {}

fn bad<T>(text: impl Into<String>) -> Result<T, ScopeError> {
    Err(ScopeError(text.into()))
}

/// What a token or a decision knows about its task's scope. No `Default`: a
/// caller must say which it means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeClaim {
    Unscoped,
    Scoped { root: Uuid, scope: Arc<TargetScope> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetScope {
    pub targets: Vec<Target>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub kind: TargetKind,
    pub ports: PortSet,
    pub requests: Option<RequestRules>,
    pub connect: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetKind {
    Host(String),
    /// The suffix without the leading `*.`.
    Wildcard(String),
    Cidr(IpNet),
}

/// Merged, sorted, inclusive port ranges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortSet(Vec<(u16, u16)>);

impl PortSet {
    pub fn contains(&self, p: u16) -> bool {
        self.0.iter().any(|&(a, b)| a <= p && p <= b)
    }

    /// The merged, sorted, inclusive `(first, last)` port ranges.
    pub fn ranges(&self) -> &[(u16, u16)] {
        &self.0
    }

    fn merged(mut ranges: Vec<(u16, u16)>) -> PortSet {
        ranges.sort_unstable();
        let mut out: Vec<(u16, u16)> = Vec::with_capacity(ranges.len());
        for (a, b) in ranges {
            match out.last_mut() {
                Some(last) if u32::from(a) <= u32::from(last.1) + 1 => last.1 = last.1.max(b),
                _ => out.push((a, b)),
            }
        }
        PortSet(out)
    }

    fn to_json(&self) -> Value {
        Value::Array(
            self.0
                .iter()
                .map(|&(a, b)| {
                    if a == b {
                        json!(a)
                    } else {
                        json!(format!("{a}-{b}"))
                    }
                })
                .collect(),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestRules {
    pub allow: Option<Vec<Rule>>,
    pub deny: Option<Vec<Rule>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub methods: MethodSet,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MethodSet {
    Any,
    /// Upper-case, sorted, deduplicated.
    Exact(Vec<String>),
}

impl MethodSet {
    fn list(&self) -> Vec<String> {
        match self {
            MethodSet::Any => vec!["*".to_string()],
            MethodSet::Exact(m) => m.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleLimits {
    pub max_rules_per_list: usize,
    pub max_methods: usize,
    pub max_path_bytes: usize,
}

impl RuleLimits {
    /// A scope target's limits (the 32-rules-in-all total is checked by
    /// `TargetScope::parse`).
    pub fn scope() -> RuleLimits {
        RuleLimits {
            max_rules_per_list: MAX_SCOPE_RULES,
            max_methods: 4,
            max_path_bytes: 96,
        }
    }

    /// A catalog entry's limits (TS21).
    pub fn catalog() -> RuleLimits {
        RuleLimits {
            max_rules_per_list: 64,
            max_methods: 8,
            max_path_bytes: 256,
        }
    }
}

// ---------------------------------------------------------------- hosts

/// A destination host in canonical form (TS18): one trailing dot stripped,
/// IDNA to punycode, lower case, numeric IPv4 spellings to dotted form, an
/// IPv4-mapped IPv6 address to the IPv4 address. IPv6 comes back without
/// brackets. `None` for an empty or unparsable host. A host is only a host:
/// any of `/ \ ? # @ :` (and `%`, which a URL parser would decode) is refused
/// before parsing; IPv6 is accepted only inside brackets.
pub fn canonical_host(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw
            .chars()
            .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return None;
    }
    if let Some(inner) = raw.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
        if inner.contains(|c: char| !(c.is_ascii_hexdigit() || c == ':' || c == '.')) {
            return None;
        }
        let ip: std::net::Ipv6Addr = inner.parse().ok()?;
        return Some(match ip.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => ip.to_string(),
        });
    }
    if raw.contains(['/', '\\', '?', '#', '@', ':', '%', '[', ']']) {
        return None;
    }
    let name = raw.strip_suffix('.').unwrap_or(raw);
    if name.is_empty() || name.starts_with('.') || name.ends_with('.') || name.contains("..") {
        return None;
    }
    let url = reqwest::Url::parse(&format!("http://{name}/")).ok()?;
    let out = match url.host_str()? {
        v6 if v6.starts_with('[') => return canonical_host(v6),
        other => other.to_string(),
    };
    // IDNA can map characters such as U+3002 to '.', so the OUTPUT is
    // validated again: at most one trailing dot, then no empty label.
    let out = out.strip_suffix('.').unwrap_or(&out);
    if out.is_empty() || out.starts_with('.') || out.ends_with('.') || out.contains("..") {
        return None;
    }
    (out.len() <= MAX_HOST_BYTES).then(|| out.to_string())
}

/// Canonical host and port; a missing port is `None` (a CONNECT without a
/// port is out of scope).
pub fn canonical_authority(host: &str, port: Option<u16>) -> Option<(String, u16)> {
    Some((canonical_host(host)?, port?))
}

/// Split a `host[:port]` authority (IPv6 only in brackets) into the canonical
/// host and the optional port.
pub fn parse_authority(authority: &str) -> Option<(String, Option<u16>)> {
    let (host, port) = if authority.starts_with('[') {
        let end = authority.find(']')?;
        let rest = &authority[end + 1..];
        let port = match rest {
            "" => None,
            r => Some(r.strip_prefix(':')?),
        };
        (&authority[..=end], port)
    } else {
        match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        }
    };
    let port = match port {
        None => None,
        Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
            Some(p.parse::<u16>().ok().filter(|&n| n != 0)?)
        }
        Some(_) => return None,
    };
    Some((canonical_host(host)?, port))
}

// ---------------------------------------------------------------- parse

const HOST_TEXT: &str =
    "host must be a DNS name or *.<suffix> with at least two labels after the *.";
const PORTS_ENTRIES: &str =
    "ports entries must be integers from 1 to 65535 or \"a-b\" ranges with a < b";
const REQUESTS_SHAPE: &str =
    "requests must be an object with allow and/or deny, each a non-empty list";

impl TargetScope {
    /// Validate and canonicalise a scope document, in the order and with the
    /// texts of spec 6.1.
    pub fn parse(v: &Value) -> Result<TargetScope, ScopeError> {
        let obj = match v.as_object() {
            Some(o) if o.len() == 1 && o.contains_key("targets") => o,
            _ => return bad("target_scope must be an object with only the member targets"),
        };
        let arr = match obj["targets"].as_array() {
            Some(a) if (1..=MAX_TARGETS).contains(&a.len()) => a,
            _ => return bad("targets must be an array of 1 to 16 targets"),
        };
        // The per-list cap is the 32-in-all total below, with its own text.
        let limits = RuleLimits {
            max_rules_per_list: usize::MAX,
            ..RuleLimits::scope()
        };
        let mut targets = Vec::with_capacity(arr.len());
        for (idx, t) in arr.iter().enumerate() {
            targets.push(Target::parse(t, idx + 1, &limits)?);
        }
        let total: usize = targets
            .iter()
            .map(|t| t.requests.as_ref().map_or(0, RequestRules::count))
            .sum();
        if total > MAX_SCOPE_RULES {
            return bad(format!(
                "the scope has {total} request rules, at most {MAX_SCOPE_RULES} are allowed"
            ));
        }
        let mut keyed: Vec<(String, usize, Target)> = targets
            .into_iter()
            .enumerate()
            .map(|(i, t)| (t.canonical_json().to_string(), i + 1, t))
            .collect();
        for i in 0..keyed.len() {
            if let Some(j) = (0..i).find(|&j| keyed[j].0 == keyed[i].0) {
                return bad(format!("target {} repeats target {}", i + 1, j + 1));
            }
        }
        keyed.sort_by(|a, b| a.0.cmp(&b.0));
        let scope = TargetScope {
            targets: keyed.into_iter().map(|(_, _, t)| t).collect(),
        };
        let n = scope.canonical_string().len();
        if n > MAX_CANONICAL_BYTES {
            return bad(format!(
                "the target scope is {n} bytes, at most {MAX_CANONICAL_BYTES} are allowed"
            ));
        }
        Ok(scope)
    }

    /// Targets sorted, ports explicit. Object keys come out alphabetical
    /// (`serde_json` without `preserve_order`; pinned by a test).
    pub fn canonical_json(&self) -> Value {
        json!({"targets": self.targets.iter().map(Target::canonical_json).collect::<Vec<_>>()})
    }

    /// Compact, no whitespace.
    pub fn canonical_string(&self) -> String {
        self.canonical_json().to_string()
    }

    /// First 12 hex characters of the sha256 of the canonical string.
    pub fn hash12(&self) -> String {
        let digest = Sha256::digest(self.canonical_string().as_bytes());
        digest.iter().take(6).map(|b| format!("{b:02x}")).collect()
    }
}

impl Serialize for TargetScope {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.canonical_json().serialize(s)
    }
}

impl<'de> Deserialize<'de> for TargetScope {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(d)?;
        TargetScope::parse(&v).map_err(serde::de::Error::custom)
    }
}

impl Target {
    fn parse(v: &Value, i: usize, limits: &RuleLimits) -> Result<Target, ScopeError> {
        let Some(obj) = v.as_object() else {
            return bad(format!("target {i} must be an object"));
        };
        for k in obj.keys() {
            if !matches!(
                k.as_str(),
                "host" | "cidr" | "ports" | "requests" | "connect"
            ) {
                let name: String = k.chars().take(32).collect();
                return bad(format!("target {i} has an unknown member {name}"));
            }
        }
        let kind = match (obj.get("host"), obj.get("cidr")) {
            (Some(h), None) => parse_host_kind(h, i)?,
            (None, Some(c)) => parse_cidr(c, i)?,
            _ => return bad(format!("target {i} needs exactly one of host and cidr")),
        };
        let ports = match obj.get("ports") {
            None => PortSet::merged(DEFAULT_PORTS.iter().map(|&p| (p, p)).collect()),
            Some(p) => parse_ports(p, i)?,
        };
        let who = format!("target {i}");
        let requests = obj
            .get("requests")
            .map(|r| RequestRules::parse(r, limits, &who))
            .transpose()?;
        let connect = match obj.get("connect") {
            None => false,
            Some(Value::Bool(b)) => {
                if requests.is_none() {
                    return bad(format!(
                        "target {i} connect only applies to a target with requests"
                    ));
                }
                *b
            }
            Some(_) => return bad(format!("target {i} connect must be a boolean")),
        };
        Ok(Target {
            kind,
            ports,
            requests,
            connect,
        })
    }

    fn canonical_json(&self) -> Value {
        let mut m = Map::new();
        match &self.kind {
            TargetKind::Host(h) => m.insert("host".into(), json!(h)),
            TargetKind::Wildcard(s) => m.insert("host".into(), json!(format!("*.{s}"))),
            TargetKind::Cidr(n) => m.insert("cidr".into(), json!(n.to_string())),
        };
        m.insert("ports".into(), self.ports.to_json());
        if let Some(r) = &self.requests {
            m.insert("requests".into(), r.canonical_json());
        }
        if self.connect {
            m.insert("connect".into(), json!(true));
        }
        Value::Object(m)
    }

    /// `host` MUST already be canonical (`canonical_host`); it is compared as
    /// given. Whether this is a name target admitting `host` on `port`
    /// (TS15): equal, or for `*.suffix` a deeper name (never the apex).
    pub fn admits_name(&self, host: &str, port: u16) -> bool {
        let name_ok = match &self.kind {
            TargetKind::Host(h) => h == host,
            TargetKind::Wildcard(s) => {
                host.len() > s.len() + 1
                    && host.ends_with(s.as_str())
                    && host[..host.len() - s.len()].ends_with('.')
            }
            TargetKind::Cidr(_) => false,
        };
        name_ok && self.ports.contains(port)
    }
}

fn parse_host_kind(h: &Value, i: usize) -> Result<TargetKind, ScopeError> {
    let Some(raw) = h.as_str() else {
        return bad(format!("target {i} {HOST_TEXT}"));
    };
    let (wild, name) = match raw.strip_prefix("*.") {
        Some(rest) => (true, rest),
        None => (false, raw),
    };
    let ip_literal = || raw.starts_with('[') || canonical_host(name).is_some_and(|c| is_ip(&c));
    if ip_literal() {
        return bad(format!(
            "target {i} host must be a name; use cidr for an address"
        ));
    }
    let Some(canon) = canonical_host(name) else {
        return bad(format!("target {i} {HOST_TEXT}"));
    };
    if name.contains('*') || canon.contains('*') {
        return bad(format!("target {i} {HOST_TEXT}"));
    }
    if wild {
        if canon.split('.').count() < 2 {
            return bad(format!("target {i} {HOST_TEXT}"));
        }
        Ok(TargetKind::Wildcard(canon))
    } else {
        Ok(TargetKind::Host(canon))
    }
}

fn is_ip(s: &str) -> bool {
    s.parse::<std::net::IpAddr>().is_ok()
}

fn parse_cidr(c: &Value, i: usize) -> Result<TargetKind, ScopeError> {
    let Some(net) = c.as_str().and_then(|s| s.parse::<IpNet>().ok()) else {
        return bad(format!(
            "target {i} cidr is not a valid IPv4 or IPv6 network"
        ));
    };
    if net != net.trunc() {
        return bad(format!(
            "target {i} cidr must be a network address (host bits zero)"
        ));
    }
    if let IpNet::V6(n) = net {
        if n.addr().to_ipv4_mapped().is_some() {
            return bad(format!(
                "target {i} cidr must not be an IPv4-mapped IPv6 network; use the IPv4 network"
            ));
        }
    }
    let floor = if net.addr().is_ipv4() { 8 } else { 32 };
    if net.prefix_len() < floor {
        return bad(format!(
            "target {i} cidr is wider than the allowed floor (IPv4 /8, IPv6 /32)"
        ));
    }
    Ok(TargetKind::Cidr(net))
}

fn parse_ports(p: &Value, i: usize) -> Result<PortSet, ScopeError> {
    let list = match p.as_array() {
        Some(l) if (1..=MAX_PORT_ENTRIES).contains(&l.len()) => l,
        _ => {
            return bad(format!(
                "target {i} ports must be 1 to {MAX_PORT_ENTRIES} entries"
            ))
        }
    };
    let mut ranges = Vec::with_capacity(list.len());
    for e in list {
        let range = match e {
            Value::Number(n) => n.as_u64().and_then(port_of).map(|p| (p, p)),
            Value::String(s) => s.split_once('-').and_then(|(a, b)| {
                let (a, b) = (parse_port_text(a)?, parse_port_text(b)?);
                (a < b).then_some((a, b))
            }),
            _ => None,
        };
        match range {
            Some(r) => ranges.push(r),
            None => return bad(format!("target {i} {PORTS_ENTRIES}")),
        }
    }
    Ok(PortSet::merged(ranges))
}

fn port_of(n: u64) -> Option<u16> {
    u16::try_from(n).ok().filter(|&p| p >= 1)
}

fn parse_port_text(s: &str) -> Option<u16> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u64>().ok().and_then(port_of)
}

// ---------------------------------------------------------------- rules

impl RequestRules {
    /// Parse a `requests` block (`{allow?, deny?}`). `who` names the owner in
    /// error texts ("target 2", "catalog entry x").
    pub fn parse(v: &Value, limits: &RuleLimits, who: &str) -> Result<RequestRules, ScopeError> {
        let shape = || ScopeError(format!("{who} {REQUESTS_SHAPE}"));
        let obj = v.as_object().filter(|o| !o.is_empty()).ok_or_else(shape)?;
        if obj.keys().any(|k| k != "allow" && k != "deny") {
            return Err(shape());
        }
        let mut next = 1usize;
        let mut list = |name: &str| -> Result<Option<Vec<Rule>>, ScopeError> {
            let Some(raw) = obj.get(name) else {
                return Ok(None);
            };
            let arr = raw.as_array().filter(|a| !a.is_empty()).ok_or_else(shape)?;
            if arr.len() > limits.max_rules_per_list {
                return bad(format!(
                    "{who} requests lists hold at most {} rules",
                    limits.max_rules_per_list
                ));
            }
            let mut rules = Vec::with_capacity(arr.len());
            for r in arr {
                rules.push(Rule::parse(r, next, limits, who)?);
                next += 1;
            }
            rules.sort_by(|a, b| {
                a.path
                    .cmp(&b.path)
                    .then_with(|| a.methods.list().cmp(&b.methods.list()))
            });
            rules.dedup();
            Ok(Some(rules))
        };
        let allow = list("allow")?;
        let deny = list("deny")?;
        Ok(RequestRules { allow, deny })
    }

    fn count(&self) -> usize {
        self.allow.as_ref().map_or(0, Vec::len) + self.deny.as_ref().map_or(0, Vec::len)
    }

    pub fn canonical_json(&self) -> Value {
        let mut m = Map::new();
        for (name, list) in [("allow", &self.allow), ("deny", &self.deny)] {
            if let Some(rules) = list {
                m.insert(
                    name.into(),
                    Value::Array(rules.iter().map(Rule::canonical_json).collect()),
                );
            }
        }
        Value::Object(m)
    }
}

impl Rule {
    fn parse(v: &Value, j: usize, limits: &RuleLimits, who: &str) -> Result<Rule, ScopeError> {
        let shape = || ScopeError(format!("{who} request rule {j} must be {{methods, path}}"));
        let obj = v.as_object().ok_or_else(shape)?;
        if obj.len() != 2 || !obj.contains_key("methods") || !obj.contains_key("path") {
            return Err(shape());
        }
        let methods = parse_methods(&obj["methods"], j, limits, who)?;
        let path = parse_path(&obj["path"], j, limits, who)?;
        Ok(Rule { methods, path })
    }

    fn canonical_json(&self) -> Value {
        json!({"methods": self.methods.list(), "path": self.path})
    }
}

fn parse_methods(
    v: &Value,
    j: usize,
    limits: &RuleLimits,
    who: &str,
) -> Result<MethodSet, ScopeError> {
    let text = || {
        ScopeError(format!(
            "{who} request rule {j} methods must be 1 to {} upper-case method tokens, or * alone",
            limits.max_methods
        ))
    };
    let arr = v
        .as_array()
        .filter(|a| (1..=limits.max_methods).contains(&a.len()))
        .ok_or_else(text)?;
    let mut out: Vec<String> = Vec::with_capacity(arr.len());
    for m in arr {
        out.push(m.as_str().ok_or_else(text)?.to_string());
    }
    if out.iter().any(|m| m == "*") {
        return if out.len() == 1 {
            Ok(MethodSet::Any)
        } else {
            Err(text())
        };
    }
    if !out.iter().all(|m| valid_method(m)) {
        return Err(text());
    }
    out.sort();
    out.dedup();
    Ok(MethodSet::Exact(out))
}

fn valid_method(m: &str) -> bool {
    let b = m.as_bytes();
    (1..=16).contains(&b.len())
        && b[0].is_ascii_uppercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
}

fn parse_path(v: &Value, j: usize, limits: &RuleLimits, who: &str) -> Result<String, ScopeError> {
    let text = ScopeError(format!(
        "{who} request rule {j} path must start with / and use at most {} bytes of the allowed characters",
        limits.max_path_bytes
    ));
    let p = v.as_str().ok_or_else(|| text.clone())?;
    let allowed = |c: char| c.is_ascii_alphanumeric() || "-._~!$&'()+,;=:@/*".contains(c);
    if !p.starts_with('/') || p.len() > limits.max_path_bytes || !p.chars().all(allowed) {
        return Err(text);
    }
    // A dot or empty segment never matches a serialised request path (dots are removed, doubled slashes are
    // refused), so such a rule would be dead without saying so. Only the final segment may be empty (trailing slash).
    let segs: Vec<&str> = p.split('/').collect();
    let last = segs.len() - 1;
    if segs
        .iter()
        .enumerate()
        .skip(1)
        .any(|(i, s)| *s == "." || *s == ".." || (s.is_empty() && i != last))
    {
        return Err(ScopeError(format!(
            "{who} request rule {j} path must not contain ., .. or empty segments"
        )));
    }
    let mut double = 0;
    for seg in p.split('/') {
        match seg {
            "**" => double += 1,
            "*" => {}
            s if s.contains('*') => return Err(wildcard_text(who, j)),
            _ => {}
        }
    }
    if double > 2 {
        return Err(wildcard_text(who, j));
    }
    Ok(p.to_string())
}

fn wildcard_text(who: &str, j: usize) -> ScopeError {
    ScopeError(format!(
        "{who} request rule {j} may use * and ** only as whole path segments, ** at most twice"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn err(v: Value) -> String {
        TargetScope::parse(&v)
            .expect_err("must be refused")
            .to_string()
    }
    fn ok(v: Value) -> TargetScope {
        TargetScope::parse(&v).expect("must parse")
    }
    fn one(t: Value) -> Value {
        json!({"targets": [t]})
    }

    #[test]
    fn scope_validation_table() {
        let rule = json!({"methods": ["GET"], "path": "/a"});
        let rows: Vec<(Value, &str)> = vec![
            (json!([]), "target_scope must be an object with only the member targets"),
            (json!({"targets": [{"host": "a.com"}], "x": 1}), "target_scope must be an object with only the member targets"),
            (json!({}), "target_scope must be an object with only the member targets"),
            (json!({"targets": []}), "targets must be an array of 1 to 16 targets"),
            (json!({"targets": "a"}), "targets must be an array of 1 to 16 targets"),
            (json!({"targets": [1]}), "target 1 must be an object"),
            (one(json!({"host": "a.com", "zzz": 1})), "target 1 has an unknown member zzz"),
            (one(json!({})), "target 1 needs exactly one of host and cidr"),
            (one(json!({"host": "a.com", "cidr": "10.0.0.0/8"})), "target 1 needs exactly one of host and cidr"),
            (one(json!({"host": "*.com"})), "target 1 host must be a DNS name or *.<suffix> with at least two labels after the *."),
            (one(json!({"host": "a.*.com"})), "target 1 host must be a DNS name or *.<suffix> with at least two labels after the *."),
            (one(json!({"host": ""})), "target 1 host must be a DNS name or *.<suffix> with at least two labels after the *."),
            (one(json!({"host": 5})), "target 1 host must be a DNS name or *.<suffix> with at least two labels after the *."),
            (one(json!({"host": "a.com:80"})), "target 1 host must be a DNS name or *.<suffix> with at least two labels after the *."),
            (one(json!({"host": "10.0.0.1"})), "target 1 host must be a name; use cidr for an address"),
            (one(json!({"host": "0x7f.1"})), "target 1 host must be a name; use cidr for an address"),
            (one(json!({"host": "[::1]"})), "target 1 host must be a name; use cidr for an address"),
            (one(json!({"cidr": "nope"})), "target 1 cidr is not a valid IPv4 or IPv6 network"),
            (one(json!({"cidr": "10.0.0.1"})), "target 1 cidr is not a valid IPv4 or IPv6 network"),
            (one(json!({"cidr": "10.0.0.1/24"})), "target 1 cidr must be a network address (host bits zero)"),
            (one(json!({"cidr": "10.0.0.0/7"})), "target 1 cidr is wider than the allowed floor (IPv4 /8, IPv6 /32)"),
            (one(json!({"cidr": "2001::/31"})), "target 1 cidr is wider than the allowed floor (IPv4 /8, IPv6 /32)"),
            (one(json!({"host": "a.com", "ports": []})), "target 1 ports must be 1 to 8 entries"),
            (one(json!({"host": "a.com", "ports": [1,2,3,4,5,6,7,8,9]})), "target 1 ports must be 1 to 8 entries"),
            (one(json!({"host": "a.com", "ports": 80})), "target 1 ports must be 1 to 8 entries"),
            (one(json!({"host": "a.com", "ports": [0]})), "target 1 ports entries must be integers from 1 to 65535 or \"a-b\" ranges with a < b"),
            (one(json!({"host": "a.com", "ports": [65536]})), "target 1 ports entries must be integers from 1 to 65535 or \"a-b\" ranges with a < b"),
            (one(json!({"host": "a.com", "ports": ["9-9"]})), "target 1 ports entries must be integers from 1 to 65535 or \"a-b\" ranges with a < b"),
            (one(json!({"host": "a.com", "ports": ["9-1"]})), "target 1 ports entries must be integers from 1 to 65535 or \"a-b\" ranges with a < b"),
            (one(json!({"host": "a.com", "ports": ["x"]})), "target 1 ports entries must be integers from 1 to 65535 or \"a-b\" ranges with a < b"),
            (one(json!({"host": "a.com", "requests": {}})), "target 1 requests must be an object with allow and/or deny, each a non-empty list"),
            (one(json!({"host": "a.com", "requests": {"allow": []}})), "target 1 requests must be an object with allow and/or deny, each a non-empty list"),
            (one(json!({"host": "a.com", "requests": {"allow": [rule.clone()], "x": []}})), "target 1 requests must be an object with allow and/or deny, each a non-empty list"),
            (one(json!({"host": "a.com", "requests": {"allow": [1]}})), "target 1 request rule 1 must be {methods, path}"),
            (one(json!({"host": "a.com", "requests": {"allow": [{"methods": ["GET"], "path": "/a", "x": 1}]}})), "target 1 request rule 1 must be {methods, path}"),
            (one(json!({"host": "a.com", "requests": {"allow": [{"methods": ["get"], "path": "/a"}]}})), "target 1 request rule 1 methods must be 1 to 4 upper-case method tokens, or * alone"),
            (one(json!({"host": "a.com", "requests": {"allow": [{"methods": [], "path": "/a"}]}})), "target 1 request rule 1 methods must be 1 to 4 upper-case method tokens, or * alone"),
            (one(json!({"host": "a.com", "requests": {"allow": [{"methods": ["*", "GET"], "path": "/a"}]}})), "target 1 request rule 1 methods must be 1 to 4 upper-case method tokens, or * alone"),
            (one(json!({"host": "a.com", "requests": {"allow": [{"methods": ["A","B","C","D","E"], "path": "/a"}]}})), "target 1 request rule 1 methods must be 1 to 4 upper-case method tokens, or * alone"),
            (one(json!({"host": "a.com", "requests": {"allow": [{"methods": ["GET"], "path": "a"}]}})), "target 1 request rule 1 path must start with / and use at most 96 bytes of the allowed characters"),
            (one(json!({"host": "a.com", "requests": {"allow": [{"methods": ["GET"], "path": "/a b"}]}})), "target 1 request rule 1 path must start with / and use at most 96 bytes of the allowed characters"),
            (one(json!({"host": "a.com", "requests": {"allow": [{"methods": ["GET"], "path": "/a%2f"}]}})), "target 1 request rule 1 path must start with / and use at most 96 bytes of the allowed characters"),
            (one(json!({"host": "a.com", "requests": {"allow": [{"methods": ["GET"], "path": "/a/./b"}]}})), "target 1 request rule 1 path must not contain ., .. or empty segments"),
            (one(json!({"host": "a.com", "requests": {"allow": [{"methods": ["GET"], "path": "/a/../b"}]}})), "target 1 request rule 1 path must not contain ., .. or empty segments"),
            (one(json!({"host": "a.com", "requests": {"allow": [{"methods": ["GET"], "path": "/a//b"}]}})), "target 1 request rule 1 path must not contain ., .. or empty segments"),
            (one(json!({"host": "a.com", "requests": {"allow": [{"methods": ["GET"], "path": "/a*b"}]}})), "target 1 request rule 1 may use * and ** only as whole path segments, ** at most twice"),
            (one(json!({"host": "a.com", "requests": {"allow": [{"methods": ["GET"], "path": "/**/**/**"}]}})), "target 1 request rule 1 may use * and ** only as whole path segments, ** at most twice"),
            (one(json!({"host": "a.com", "connect": 1, "requests": {"allow": [rule.clone()]}})), "target 1 connect must be a boolean"),
            (one(json!({"host": "a.com", "connect": true})), "target 1 connect only applies to a target with requests"),
            (json!({"targets": [{"host": "a.com"}, {"host": "A.com."}]}), "target 2 repeats target 1"),
        ];
        for (input, want) in rows {
            assert_eq!(err(input.clone()), want, "input {input}");
        }
        // Valid siblings of the rows above.
        for good in [
            json!({"host": "a.com"}),
            json!({"host": "*.a.com"}),
            json!({"host": "a.com", "ports": [1, "2-3", 65535]}),
            json!({"cidr": "10.0.0.0/8"}),
            json!({"cidr": "2001::/32"}),
            json!({"host": "a.com", "requests": {"allow": [{"methods": ["*"], "path": "/a/*/**"}], "deny": [{"methods": ["GET", "POST"], "path": "/"}]}}),
            json!({"host": "a.com", "connect": true, "requests": {"deny": [{"methods": ["DELETE"], "path": "/**"}]}}),
        ] {
            ok(one(good));
        }
    }

    #[test]
    fn rule_total_and_size_texts() {
        let rules = |n: usize| -> Vec<Value> {
            (0..n)
                .map(|i| json!({"methods": ["GET"], "path": format!("/p{i}")}))
                .collect()
        };
        let t = |a: Vec<Value>, b: Vec<Value>| {
            json!({"targets": [
                {"host": "a.com", "requests": {"allow": a}},
                {"host": "b.com", "requests": {"allow": b}},
            ]})
        };
        ok(t(rules(16), rules(16)));
        assert_eq!(
            err(t(rules(17), rules(16))),
            "the scope has 33 request rules, at most 32 are allowed"
        );
        let big = json!({"host": "a.com", "requests": {"allow": rules(32)}});
        ok(one(big));
        let big = json!({"host": "a.com", "requests": {"allow": rules(33)}});
        assert_eq!(
            err(one(big)),
            "the scope has 33 request rules, at most 32 are allowed"
        );
    }

    #[test]
    fn canonical_form_is_order_independent_and_idempotent() {
        let a = ok(json!({"targets": [
            {"host": "B.example.com.", "ports": [443, 80]},
            {"cidr": "10.0.0.0/24"},
            {"host": "a.example.com", "requests": {
                "deny": [{"methods": ["POST", "GET"], "path": "/z"}, {"methods": ["*"], "path": "/a"}],
                "allow": [{"methods": ["GET"], "path": "/b"}, {"methods": ["GET"], "path": "/a"}]}},
        ]}));
        let b = ok(json!({"targets": [
            {"host": "a.example.com", "requests": {
                "allow": [{"methods": ["GET"], "path": "/a"}, {"methods": ["GET"], "path": "/b"}],
                "deny": [{"methods": ["*"], "path": "/a"}, {"methods": ["POST", "GET"], "path": "/z"}]}},
            {"cidr": "10.0.0.0/24", "ports": [443, 80]},
            {"host": "b.example.com", "ports": [80, 443]},
        ]}));
        assert_eq!(a, b);
        assert_eq!(a.canonical_string(), b.canonical_string());
        let again = ok(a.canonical_json());
        assert_eq!(again, a);
        assert_eq!(again.canonical_json(), a.canonical_json());
        // Methods sorted, rules sorted by path then methods.
        let c = a.canonical_json();
        let deny = &c["targets"][1]["requests"]["deny"];
        assert_eq!(deny[0], json!({"methods": ["*"], "path": "/a"}));
        assert_eq!(deny[1], json!({"methods": ["GET", "POST"], "path": "/z"}));
        assert!(!a.canonical_string().contains(' '));
    }

    #[test]
    fn ports_are_sorted_merged_and_deduplicated() {
        let s = ok(one(
            json!({"host": "a.com", "ports": [443, "8000-8100", 80, 81, 80, "8050-8200"]}),
        ));
        assert_eq!(
            s.canonical_json()["targets"][0]["ports"],
            json!(["80-81", 443, "8000-8200"])
        );
        let t = &s.targets[0];
        assert!(t.ports.contains(80) && t.ports.contains(81) && t.ports.contains(443));
        assert!(t.ports.contains(8000) && t.ports.contains(8200));
        assert!(!t.ports.contains(82) && !t.ports.contains(8201) && !t.ports.contains(444));
        let s = ok(one(json!({"host": "a.com", "ports": [443, "80-443"]})));
        assert_eq!(s.canonical_json()["targets"][0]["ports"], json!(["80-443"]));
    }

    #[test]
    fn a_target_without_ports_is_stored_with_80_and_443() {
        let a = ok(one(json!({"host": "a.com"})));
        let b = ok(one(json!({"host": "a.com", "ports": [443, 80]})));
        assert_eq!(a, b);
        assert_eq!(a.canonical_json()["targets"][0]["ports"], json!([80, 443]));
        assert!(a.targets[0].ports.contains(80) && a.targets[0].ports.contains(443));
        assert!(!a.targets[0].ports.contains(8080));
    }

    #[test]
    fn host_canonicalisation_table() {
        let long = format!("{}.com", "a".repeat(250));
        let rows: Vec<(&str, Option<&str>)> = vec![
            ("Example.COM", Some("example.com")),
            ("example.com.", Some("example.com")),
            ("example.com..", None),
            ("bücher.example", Some("xn--bcher-kva.example")),
            ("xn--bcher-kva.example", Some("xn--bcher-kva.example")),
            ("0x7f.1", Some("127.0.0.1")),
            ("2130706433", Some("127.0.0.1")),
            ("127.0.0.1", Some("127.0.0.1")),
            ("[::ffff:127.0.0.1]", Some("127.0.0.1")),
            ("[::ffff:7f00:1]", Some("127.0.0.1")),
            ("[::1]", Some("::1")),
            ("[2001:DB8::1]", Some("2001:db8::1")),
            ("::1", None),
            ("", None),
            (".", None),
            ("a.com:80", None),
            ("a@b.com", None),
            ("a.com/x", None),
            ("a.com\\@b", None),
            ("a.com?x", None),
            ("a.com#x", None),
            ("a b.com", None),
            ("a%2eb.com", None),
            ("[::1]:80", None),
            (long.as_str(), None),
        ];
        for (raw, want) in rows {
            assert_eq!(canonical_host(raw).as_deref(), want, "raw {raw:?}");
        }
        assert_eq!(
            canonical_authority("Example.COM.", Some(443)),
            Some(("example.com".into(), 443))
        );
        assert_eq!(canonical_authority("example.com", None), None);
        assert_eq!(canonical_authority("a.com:1", Some(1)), None);
        assert_eq!(
            parse_authority("Example.com:8443"),
            Some(("example.com".into(), Some(8443)))
        );
        assert_eq!(
            parse_authority("[::1]:8443"),
            Some(("::1".into(), Some(8443)))
        );
        assert_eq!(parse_authority("[::1]"), Some(("::1".into(), None)));
        assert_eq!(
            parse_authority("example.com"),
            Some(("example.com".into(), None))
        );
        assert_eq!(parse_authority("::1"), None);
        assert_eq!(parse_authority("a.com:x"), None);
        assert_eq!(parse_authority("a@b.com:80"), None);
    }

    #[test]
    fn wildcard_suffix_never_matches_the_apex_and_matches_deep_labels() {
        let s = ok(one(json!({"host": "*.Staging.Example.com"})));
        let t = &s.targets[0];
        assert!(t.admits_name("a.staging.example.com", 443));
        assert!(t.admits_name("a.b.c.staging.example.com", 80));
        assert!(!t.admits_name("staging.example.com", 443));
        assert!(!t.admits_name("xstaging.example.com", 443));
        assert!(!t.admits_name("a.staging.example.com", 8080));
        assert!(!t.admits_name("a.staging.example.com.evil.com", 443));
        let h = ok(one(json!({"host": "app.example.com", "ports": [8443]})));
        assert!(h.targets[0].admits_name("app.example.com", 8443));
        assert!(!h.targets[0].admits_name("x.app.example.com", 8443));
        assert!(!h.targets[0].admits_name("app.example.com", 443));
        let c = ok(one(json!({"cidr": "10.0.0.0/8"})));
        assert!(!c.targets[0].admits_name("10.0.0.1", 80));
    }

    #[test]
    fn port_set_ranges_are_merged_and_sorted() {
        let s =
            ok(json!({"targets": [{"cidr": "10.0.0.0/24", "ports": [22, "8000-8100", 23, 8101]}]}));
        let TargetKind::Cidr(_) = &s.targets[0].kind else {
            panic!("cidr")
        };
        assert_eq!(s.targets[0].ports.ranges(), &[(22, 23), (8000, 8101)]);
    }

    #[test]
    fn cidr_floor_and_host_bits() {
        ok(one(json!({"cidr": "10.0.0.0/8"})));
        ok(one(json!({"cidr": "10.1.2.3/32"})));
        ok(one(json!({"cidr": "2001:db8::/32"})));
        ok(one(json!({"cidr": "2001:db8::1/128"})));
        assert!(TargetScope::parse(&one(json!({"cidr": "10.0.0.0/7"}))).is_err());
        assert!(TargetScope::parse(&one(json!({"cidr": "10.0.0.1/8"}))).is_err());
        assert!(TargetScope::parse(&one(json!({"cidr": "2001:db8::1/32"}))).is_err());
        let s = ok(one(json!({"cidr": "2001:0DB8:0:0::/32"})));
        assert_eq!(
            s.canonical_json()["targets"][0]["cidr"],
            json!("2001:db8::/32")
        );
    }

    #[test]
    fn limits_hold_at_the_boundary_and_fail_one_past() {
        // 16 targets
        let t = |n: usize| json!({"targets": (0..n).map(|i| json!({"host": format!("h{i}.a.com")})).collect::<Vec<_>>()});
        ok(t(16));
        assert_eq!(err(t(17)), "targets must be an array of 1 to 16 targets");
        // 96-byte path
        let p = |n: usize| {
            one(
                json!({"host": "a.com", "requests": {"allow": [{"methods": ["GET"], "path": format!("/{}", "a".repeat(n - 1))}]}}),
            )
        };
        ok(p(96));
        assert!(err(p(97)).contains("path must start with / and use at most 96 bytes"));
        // 4 methods
        let m = |n: usize| {
            one(
                json!({"host": "a.com", "requests": {"allow": [{"methods": (0..n).map(|i| format!("M{i}")).collect::<Vec<_>>(), "path": "/"}]}}),
            )
        };
        ok(m(4));
        assert!(err(m(5)).contains("methods must be 1 to 4"));
        // 8 ports entries
        let pt = |n: usize| {
            one(json!({"host": "a.com", "ports": (1..=n).map(|i| i * 10).collect::<Vec<_>>()}))
        };
        ok(pt(8));
        assert_eq!(err(pt(9)), "target 1 ports must be 1 to 8 entries");
        // 2048 bytes canonical: 16 targets whose canonical text is sized to the limit.
        let sized = |extra: usize| {
            let mut targets: Vec<Value> = (0..16)
                .map(|i| json!({"host": format!("h{i:02}.example.com")}))
                .collect();
            // Grow the first host's name with a long label (<= 63 bytes per label) to hit the size exactly.
            let mut remaining = extra;
            let mut i = 0usize;
            while remaining > 0 {
                let take = remaining.min(60);
                let label = "x".repeat(take);
                let cur = targets[i % 16]["host"].as_str().unwrap().to_string();
                targets[i % 16] = json!({"host": format!("{label}.{cur}")});
                remaining = remaining.saturating_sub(take + 1);
                i += 1;
            }
            json!({"targets": targets})
        };
        let base = ok(sized(0)).canonical_string().len();
        assert!(base < 2048);
        // Find an `extra` whose canonical size is exactly 2048, then one more byte.
        let mut found = None;
        for extra in 1000..1600usize {
            let sc = sized(extra);
            if let Ok(s) = TargetScope::parse(&sc) {
                if s.canonical_string().len() == 2048 {
                    found = Some(extra);
                }
            }
        }
        let extra = found.expect("a scope of exactly 2048 bytes exists");
        let mut over = None;
        for e in extra..extra + 8 {
            if let Err(e2) = TargetScope::parse(&sized(e)) {
                over = Some(e2.to_string());
                break;
            }
        }
        let over = over.expect("one past is refused");
        assert!(
            over.starts_with("the target scope is ")
                && over.ends_with(" bytes, at most 2048 are allowed"),
            "{over}"
        );
    }

    #[test]
    fn connect_without_requests_is_refused() {
        assert_eq!(
            err(one(json!({"host": "a.com", "connect": false}))),
            "target 1 connect only applies to a target with requests"
        );
        let s = ok(one(
            json!({"host": "a.com", "connect": true, "requests": {"deny": [{"methods": ["*"], "path": "/x"}]}}),
        ));
        assert!(s.targets[0].connect);
        assert_eq!(s.canonical_json()["targets"][0]["connect"], json!(true));
        let s = ok(one(
            json!({"host": "a.com", "connect": false, "requests": {"deny": [{"methods": ["*"], "path": "/x"}]}}),
        ));
        assert!(s.canonical_json()["targets"][0].get("connect").is_none());
    }

    #[test]
    fn duplicate_targets_are_refused() {
        assert_eq!(
            err(
                json!({"targets": [{"host": "a.com"}, {"host": "b.com"}, {"host": "a.com", "ports": [80, 443]}]})
            ),
            "target 3 repeats target 1"
        );
        ok(json!({"targets": [{"host": "a.com"}, {"host": "a.com", "ports": [80]}]}));
    }

    fn host_inputs() -> Vec<String> {
        let mut v: Vec<String> = [
            "Example.COM",
            "example.com.",
            "example.com..",
            "bücher.example",
            "Bücher.Example",
            "xn--bcher-kva.example",
            "0x7f.1",
            "2130706433",
            "127.0.0.1",
            "0177.0.0.1",
            "[::ffff:127.0.0.1]",
            "[::1]",
            "[2001:DB8::1]",
            "::1",
            "",
            ".",
            "a.com:80",
            "a@b.com",
            "a.com/x",
            "a.com\\@b",
            "a.com。",
            "a。。com",
            "x。。a.com",
            "０x7f.1",
            "ａ.com",
            "faß.de",
            "ΣΑΣ.gr",
            "a\u{200b}b.com",
            "localhost",
            "a.com\t",
            " a.com",
            "a.com\n",
            "a\u{0}b.com",
            "a\u{7f}.com",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        v.push(host_of_len(253));
        v.push(host_of_len(254));
        v
    }

    fn host_of_len(n: usize) -> String {
        // labels of at most 63 bytes joined by dots, total exactly n bytes
        let mut out = String::new();
        while out.len() < n {
            let room = n - out.len();
            let take = room.min(63);
            if !out.is_empty() {
                out.push('.');
                if room == 1 {
                    out.push('a');
                    break;
                }
            }
            let take = take.min(n - out.len());
            out.push_str(&"a".repeat(take));
        }
        out.truncate(n);
        out
    }

    #[test]
    fn host_canonicalisation_edge_rows() {
        let c = |s: &str| canonical_host(s);
        assert_eq!(c("a.com。").as_deref(), Some("a.com"));
        assert_eq!(c("a。。com"), None);
        assert_eq!(c("x。。a.com"), None);
        assert_eq!(c("０x7f.1").as_deref(), Some("127.0.0.1"));
        assert_eq!(c("ａ.com").as_deref(), Some("a.com"));
        assert_eq!(
            c("Bücher.Example").as_deref(),
            Some("xn--bcher-kva.example")
        );
        assert_eq!(c("0177.0.0.1").as_deref(), Some("127.0.0.1"));
        assert_eq!(c("localhost").as_deref(), Some("localhost"));
        for ctl in [
            "a.com\t",
            " a.com",
            "a.com\n",
            "a\u{0}b.com",
            "a\u{7f}.com",
            "a b.com",
            "a\u{a0}b.com",
        ] {
            assert_eq!(c(ctl), None, "{ctl:?}");
        }
        // ß and final sigma stay distinct from their folded forms (non-transitional IDNA).
        let ss = c("faß.de").expect("ß host");
        assert_ne!(ss, "fass.de");
        assert!(c("ΣΑΣ.gr").is_some());
        // A zero-width character never survives into the output.
        if let Some(z) = c("a\u{200b}b.com") {
            assert!(z.is_ascii() && !z.contains('\u{200b}'), "{z}");
        }
        // 253-byte boundary.
        assert_eq!(host_of_len(253).len(), 253);
        assert!(c(&host_of_len(253)).is_some());
        assert!(c(&host_of_len(254)).is_none());
    }

    #[test]
    fn canonical_host_is_idempotent_over_the_table() {
        for raw in host_inputs() {
            if let Some(c1) = canonical_host(&raw) {
                // IPv6 comes back unbracketed; re-feed it bracketed.
                let again = if c1.contains(':') {
                    canonical_host(&format!("[{c1}]"))
                } else {
                    canonical_host(&c1)
                };
                assert_eq!(again.as_deref(), Some(c1.as_str()), "raw {raw:?}");
            }
        }
    }

    #[test]
    fn idna_dots_never_make_an_empty_label_that_a_wildcard_admits() {
        let s = ok(one(json!({"host": "*.a.com"})));
        let t = &s.targets[0];
        for raw in ["x。。a.com", "x..a.com", ".a.com", "x.a.com。。"] {
            match canonical_host(raw) {
                None => {}
                Some(h) => assert!(!t.admits_name(&h, 443) || !h.contains(".."), "{raw}"),
            }
        }
        assert_eq!(canonical_host("x。。a.com"), None);
        assert!(t.admits_name(&canonical_host("x。a.com").unwrap(), 443));
    }

    #[test]
    fn a_trailing_dot_destination_matches_the_wildcard_through_canonical_host() {
        let s = ok(one(json!({"host": "*.example.com"})));
        let h = canonical_host("staging.example.com.").unwrap();
        assert_eq!(h, "staging.example.com");
        assert!(s.targets[0].admits_name(&h, 443));
        assert!(!s.targets[0].admits_name(&canonical_host("example.com.").unwrap(), 443));
        let s = ok(one(json!({"host": "localhost"})));
        assert!(s.targets[0].admits_name("localhost", 80));
    }

    #[test]
    fn authority_port_zero_and_overflow_are_refused() {
        assert_eq!(parse_authority("a.com:0"), None);
        assert_eq!(parse_authority("a.com:65536"), None);
        assert_eq!(parse_authority("[::1]:0"), None);
        assert_eq!(
            parse_authority("a.com:65535"),
            Some(("a.com".into(), Some(65535)))
        );
        assert_eq!(parse_authority("a.com:1"), Some(("a.com".into(), Some(1))));
    }

    #[test]
    fn ipv4_mapped_ipv6_cidrs_are_refused() {
        let want = "target 1 cidr must not be an IPv4-mapped IPv6 network; use the IPv4 network";
        for c in [
            "::ffff:0:0/96",
            "::ffff:10.0.0.0/104",
            "::ffff:a00:0/104",
            "::FFFF:0:0/112",
        ] {
            assert_eq!(err(one(json!({"cidr": c}))), want, "{c}");
        }
        ok(one(json!({"cidr": "2001:db8::/32"})));
    }

    #[test]
    fn canonical_key_order_is_pinned() {
        let s = ok(one(json!({"host": "a.com", "connect": true, "requests": {
            "deny": [{"path": "/x", "methods": ["GET"]}], "allow": [{"path": "/a", "methods": ["*"]}]}})));
        assert_eq!(
            s.canonical_string(),
            r#"{"targets":[{"connect":true,"host":"a.com","ports":[80,443],"requests":{"allow":[{"methods":["*"],"path":"/a"}],"deny":[{"methods":["GET"],"path":"/x"}]}}]}"#
        );
        // Guard: the canonical text depends on serde_json's default sorted maps.
        let v: Value = serde_json::from_str(r#"{"b":1,"a":2}"#).unwrap();
        assert_eq!(
            v.to_string(),
            r#"{"a":2,"b":1}"#,
            "serde_json preserve_order must stay off"
        );
    }

    #[test]
    fn equal_rules_are_deduplicated_after_sorting() {
        let a = ok(one(json!({"host": "a.com", "requests": {"allow": [
            {"methods": ["GET", "GET"], "path": "/a"}, {"methods": ["GET"], "path": "/a"}]}})));
        let b = ok(one(
            json!({"host": "a.com", "requests": {"allow": [{"methods": ["GET"], "path": "/a"}]}}),
        ));
        assert_eq!(a, b);
        assert_eq!(a.canonical_string(), b.canonical_string());
    }

    #[test]
    fn hash12_is_stable() {
        let a = ok(one(json!({"host": "a.com"})));
        let b = ok(one(json!({"host": "A.com.", "ports": [443, 80]})));
        assert_eq!(a.hash12(), b.hash12());
        assert_eq!(a.hash12().len(), 12);
        assert!(a
            .hash12()
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_ne!(a.hash12(), ok(one(json!({"host": "b.com"}))).hash12());
        // sha256 of the compact canonical text, pinned.
        assert_eq!(
            a.canonical_string(),
            r#"{"targets":[{"host":"a.com","ports":[80,443]}]}"#
        );
        assert_eq!(a.hash12(), "784a9c6641b8");
    }

    #[test]
    fn catalog_limits_differ_from_scope_limits() {
        let rules = |n: usize, path: String| -> Value {
            json!({"allow": (0..n).map(|_| json!({"methods": ["GET"], "path": path.clone()})).collect::<Vec<_>>()})
        };
        let c = RuleLimits::catalog();
        assert!(RequestRules::parse(&rules(64, "/a".into()), &c, "catalog entry x").is_ok());
        assert!(RequestRules::parse(&rules(65, "/a".into()), &c, "catalog entry x").is_err());
        let path256 = format!("/{}", "a".repeat(255));
        assert!(RequestRules::parse(&rules(1, path256.clone()), &c, "catalog entry x").is_ok());
        assert!(
            RequestRules::parse(&rules(1, format!("{path256}a")), &c, "catalog entry x").is_err()
        );
        assert!(RequestRules::parse(&rules(1, path256), &RuleLimits::scope(), "target 1").is_err());
        let eight = json!({"allow": [{"methods": ["A","B","C","D","E","F","G","H"], "path": "/"}]});
        assert!(RequestRules::parse(&eight, &c, "catalog entry x").is_ok());
        assert!(RequestRules::parse(&eight, &RuleLimits::scope(), "target 1").is_err());
        let e = RequestRules::parse(&json!({"allow": []}), &c, "catalog entry x").unwrap_err();
        assert!(e
            .to_string()
            .starts_with("catalog entry x requests must be"));
    }

    #[test]
    fn rule_path_grammar_table() {
        let p = |path: &str| {
            one(
                json!({"host": "a.com", "requests": {"allow": [{"methods": ["GET"], "path": path}]}}),
            )
        };
        for good in [
            "/",
            "/a",
            "/a/",
            "/a/b-c._~!$&'()+,;=:@",
            "/*",
            "/**",
            "/a/*/b",
            "/a/**/b/**",
            "/**/x/*",
            "/A/B",
        ] {
            assert!(TargetScope::parse(&p(good)).is_ok(), "{good}");
        }
        for bad in [
            "", "a", "*", "/a b", "/a?x", "/a#x", "/a%20", "/a\\b", "/é", "/a\"b", "/a[b]",
            "/a{b}", "/a|b", "/a^b", "/a`b",
        ] {
            assert!(TargetScope::parse(&p(bad)).is_err(), "{bad}");
        }
        for bad in [
            "/a*",
            "/*a",
            "/a*b",
            "/***",
            "/a/**b",
            "/**/**/**",
            "/**/a/**/b/**",
        ] {
            assert_eq!(err(p(bad)), "target 1 request rule 1 may use * and ** only as whole path segments, ** at most twice", "{bad}");
        }
    }

    #[test]
    fn a_scope_in_a_token_is_the_canonical_form_not_the_stored_text() {
        let messy = json!({"targets": [
            {"host": "B.example.com.", "ports": [443, 80]},
            {"cidr": "10.0.0.0/24"},
        ]});
        let parsed = ok(messy.clone());
        // Serialize is exactly canonical_json.
        assert_eq!(
            serde_json::to_value(&parsed).unwrap(),
            parsed.canonical_json()
        );
        // Deserialize validates and canonicalises: a stored (non-canonical) value comes out canonical.
        let de: TargetScope = serde_json::from_value(messy).unwrap();
        assert_eq!(de, parsed);
        assert_eq!(serde_json::to_value(&de).unwrap(), parsed.canonical_json());
        let s = serde_json::to_string(&de).unwrap();
        assert_eq!(s, parsed.canonical_string());
        // A malformed claim does not deserialize (never downgrades to unscoped).
        assert!(serde_json::from_value::<TargetScope>(
            json!({"targets": [{"host": "a.com", "x": 1}]})
        )
        .is_err());
        assert!(serde_json::from_value::<TargetScope>(json!({"targets": []})).is_err());
        assert!(serde_json::from_value::<TargetScope>(json!(null)).is_err());
        // Derive contract.
        let c = ScopeClaim::Scoped {
            root: uuid::Uuid::nil(),
            scope: std::sync::Arc::new(parsed.clone()),
        };
        assert_eq!(c.clone(), c);
        assert_ne!(c, ScopeClaim::Unscoped);
        let _ = format!("{c:?} {:?}", ScopeError("x".into()));
    }
}
