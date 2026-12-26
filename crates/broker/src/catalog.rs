//! Operator-declared catalog of brokered upstreams (spec §5.1). A `Host`
//! entry with no `credential_ref` is a passthrough route (spec §3.1) — the
//! only way a workload gets arbitrary egress without a NetworkPolicy
//! exception. A `Range` entry (M2d part 3, spec E2/E4) is never a
//! passthrough: it always requires a capability token naming it, regardless
//! of `credential_ref` — see `CatalogEntry::auth_required()`.
//!
//! **Fail-closed by construction, not by convention (Ruling 1 of the M2d
//! part 3 review):** `Catalog::route` is *not* `pub`. There is no public way
//! to route a request against a `Catalog` whose `Range` entries have not
//! passed `validate_ranges` against the deny-list. The only public route is
//! `ServableCatalog::route`; the only way to obtain a `ServableCatalog` is
//! `Catalog::into_servable`, which runs `validate_ranges` first and returns
//! `Err` instead of a value if any `Range` entry fails it. A `Host`-only
//! catalog pays nothing for this: `into_servable` on a catalog with no
//! `Range` entries always succeeds, deny-list declared or not.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::scope::{RequestRules, RuleLimits};

/// The name of a credential a workload is allowed to spend — never the
/// secret itself. By convention this equals the `id` of the `CatalogEntry`
/// it authorizes; that equality is the entire fail-closed check in the
/// proxy (Task 10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialId(pub String);

/// Where the broker stamps the credential onto the outbound request.
/// `Header` keeps its original bare-string JSON shape (`"header"`) so every
/// catalog written before `Body`/`Basic` existed keeps deserialising
/// unchanged; `Body`/`Basic` carry a payload (which field to stamp, or
/// which field holds the Basic username) so they're `{"type": ..., ...}`
/// objects instead. Serde's derive can't mix a bare-string variant with
/// tagged-object variants in one enum, so (de)serialization is hand-written
/// below via an untagged intermediate representation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CredentialPosition {
    /// The default: a `Tunnel` entry never has a `position` field (schema
    /// forbids one -- T2), so serde needs a value to fill in when
    /// deserializing one. Meaningless for `Tunnel` in practice: `position`
    /// is only ever read by `proxy.rs`'s HTTP stamping path, which a
    /// `Tunnel` entry never reaches (see `auth_required`'s doc).
    #[default]
    Header,
    /// Stamp the secret into a form field of this name, replacing any
    /// caller-supplied value for it.
    Body { field: String },
    /// Stamp `Authorization: Basic base64(<username_field's body value>:<secret>)`.
    Basic { username_field: String },
    /// `{"type":"header","name":N}`: stamp the RAW secret (no `Bearer ` prefix) into header N. The bare string `"header"`
    /// above is `Authorization: Bearer`; do not confuse the two.
    NamedHeader { name: String },
    /// `{"type":"query","param":P}`: set query parameter P to the secret, removing every caller pair that names P.
    Query { param: String },
    /// `{"type":"json_body","field":F}`: set top-level JSON member F to the secret, removing the caller's.
    JsonBody { field: String },
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CredentialPositionRepr {
    Header(String),
    Tagged {
        #[serde(rename = "type")]
        kind: String,
        #[serde(default)]
        field: Option<String>,
        #[serde(default)]
        username_field: Option<String>,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        param: Option<String>,
    },
}

impl<'de> Deserialize<'de> for CredentialPosition {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error;
        match CredentialPositionRepr::deserialize(deserializer)? {
            CredentialPositionRepr::Header(s) if s == "header" => Ok(CredentialPosition::Header),
            CredentialPositionRepr::Header(s) => Err(D::Error::custom(format!(
                "unknown credential position {s:?}"
            ))),
            CredentialPositionRepr::Tagged {
                kind,
                field,
                username_field,
                name,
                param,
            } => match kind.as_str() {
                "body" => field
                    .map(|field| CredentialPosition::Body { field })
                    .ok_or_else(|| {
                        D::Error::custom("credential position 'body' requires a 'field'")
                    }),
                "basic" => username_field
                    .map(|username_field| CredentialPosition::Basic { username_field })
                    .ok_or_else(|| {
                        D::Error::custom("credential position 'basic' requires a 'username_field'")
                    }),
                "header" => name
                    .map(|name| CredentialPosition::NamedHeader { name })
                    .ok_or_else(|| {
                        D::Error::custom(
                            "credential position 'header' as an object requires a 'name' (the bare string \"header\" \
                             means Authorization: Bearer)",
                        )
                    }),
                "query" => param
                    .map(|param| CredentialPosition::Query { param })
                    .ok_or_else(|| D::Error::custom("credential position 'query' requires a 'param'")),
                "json_body" => field
                    .map(|field| CredentialPosition::JsonBody { field })
                    .ok_or_else(|| D::Error::custom("credential position 'json_body' requires a 'field'")),
                other => Err(D::Error::custom(format!(
                    "unknown credential position type {other:?}"
                ))),
            },
        }
    }
}

impl Serialize for CredentialPosition {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;
        match self {
            CredentialPosition::Header => serializer.serialize_str("header"),
            CredentialPosition::Body { field } => {
                let mut m = serializer.serialize_map(Some(2))?;
                m.serialize_entry("type", "body")?;
                m.serialize_entry("field", field)?;
                m.end()
            }
            CredentialPosition::Basic { username_field } => {
                let mut m = serializer.serialize_map(Some(2))?;
                m.serialize_entry("type", "basic")?;
                m.serialize_entry("username_field", username_field)?;
                m.end()
            }
            CredentialPosition::NamedHeader { name } => {
                let mut m = serializer.serialize_map(Some(2))?;
                m.serialize_entry("type", "header")?;
                m.serialize_entry("name", name)?;
                m.end()
            }
            CredentialPosition::Query { param } => {
                let mut m = serializer.serialize_map(Some(2))?;
                m.serialize_entry("type", "query")?;
                m.serialize_entry("param", param)?;
                m.end()
            }
            CredentialPosition::JsonBody { field } => {
                let mut m = serializer.serialize_map(Some(2))?;
                m.serialize_entry("type", "json_body")?;
                m.serialize_entry("field", field)?;
                m.end()
            }
        }
    }
}

/// The scheme the broker uses to originate the *upstream* leg of a request.
/// Added 2026-09-12 (spec §5.1 amendment) after the e2e work found the
/// broker could only ever reach publicly-CA-signed HTTPS hosts — the
/// upstream URL was hardcoded to `https://`, which structurally ruled out
/// fronting an in-cluster service (a RAG capability, an internal API) that
/// is normally reached over plain HTTP on the cluster network rather than
/// the public internet.
///
/// Defaults to `Https` via `Default` + `#[serde(default)]` on
/// `CatalogEntry::scheme`, so every catalog that predates this field, and
/// every existing test, keeps its exact prior behavior. This is deliberately
/// *only* a scheme switch: it does not add custom CA trust or
/// `danger_accept_invalid_certs` to the production client. A self-signed
/// HTTPS upstream is still unsupported and stays deferred to M2 — `Http` is
/// the escape hatch for an in-cluster upstream that has no TLS at all, not a
/// way to skip certificate validation for one that does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum UpstreamScheme {
    Http,
    #[default]
    Https,
}

impl std::fmt::Display for UpstreamScheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpstreamScheme::Http => write!(f, "http"),
            UpstreamScheme::Https => write!(f, "https"),
        }
    }
}

/// A pointer to where the real secret lives, never the secret itself.
///
/// `kind` is one of `"Secret"` and `"file"` (a file under the broker's secrets directory; the two are equivalent),
/// `"k8s"` (an external Kubernetes Secret, `kubeclaw-secrets-external/<name>#<key>`) or `"vault"` (an external Vault
/// KV v2 value). Carried as a string so a future backend is a new `SecretStore` impl plus a `kind`, not a schema
/// rewrite (spec section 5.3, 4.5).
///
/// In memory every kind uses `name` and `key`; for `"vault"` they hold `<mount>/<path>` and the field. The JSON wire
/// form of a vault ref is `{kind, path, field}` (spec 4.5): `SecretRefWire` does the translation in both directions,
/// so no struct literal elsewhere in the workspace changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "SecretRefWire", into = "SecretRefWire")]
pub struct SecretRef {
    pub kind: String,
    pub name: String,
    pub key: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SecretRefWire {
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    field: Option<String>,
}

impl TryFrom<SecretRefWire> for SecretRef {
    type Error = String;

    fn try_from(w: SecretRefWire) -> Result<Self, String> {
        match w.kind.as_str() {
            "Secret" | "file" | "k8s" => match (w.name, w.key, w.path, w.field) {
                (Some(name), Some(key), None, None) if !name.is_empty() && !key.is_empty() => {
                    Ok(SecretRef { kind: w.kind, name, key })
                }
                _ => Err(format!(
                    "credential_ref of kind '{}' needs a non-empty name and key, and no path or field",
                    w.kind
                )),
            },
            "vault" => match (w.name, w.key, w.path, w.field) {
                (None, None, Some(path), Some(field)) if !path.is_empty() && !field.is_empty() => {
                    Ok(SecretRef { kind: w.kind, name: path, key: field })
                }
                _ => Err("credential_ref of kind 'vault' needs a non-empty path and field, and no name or key"
                    .to_string()),
            },
            other => Err(format!(
                "credential_ref kind '{other}' is not one of Secret, file, k8s, vault"
            )),
        }
    }
}

impl From<SecretRef> for SecretRefWire {
    fn from(r: SecretRef) -> Self {
        if r.kind == "vault" {
            SecretRefWire {
                kind: r.kind,
                name: None,
                key: None,
                path: Some(r.name),
                field: Some(r.key),
            }
        } else {
            SecretRefWire {
                kind: r.kind,
                name: Some(r.name),
                key: Some(r.key),
                path: None,
                field: None,
            }
        }
    }
}

/// The upstream a `CatalogEntry` may be dialed against. `Host` keeps
/// today's single-server meaning; `Range` (M2d part 3, spec E2) lets an
/// operator approve an IPv4 CIDR plus an explicit port list instead of one
/// server. Flattened onto `CatalogEntry`'s JSON so an existing `host`/
/// `port` catalog keeps deserialising unchanged. `#[serde(untagged)]` alone
/// would happily ignore an entry naming fields from both shapes (extra keys
/// an untagged variant doesn't ask for are just left unread) -- it is
/// `Catalog::from_json`'s schema validation (a `oneOf` union,
/// `crates/proto/schemas/catalog.schema.json`), run *before* this enum ever
/// sees the JSON, that is the actual gate against a mixed entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Destination {
    Host {
        host: String,
        port: u16,
    },
    Range {
        cidr: String,
        ports: Vec<u16>,
    },
    Tunnel {
        tunnel_host: String,
        tunnel_port: u16,
    },
    /// Risk 97 gap-closure: a destination-less entry -- a verify secret
    /// has no upstream to dial, it is pure local HMAC computation. The
    /// shared `CatalogEntry.credential_ref` field (schema: required on
    /// this arm) is where the signing secret itself lives; `algorithm`
    /// is schema-pinned to `"hmac_sha256"` (the schema's `const` is the
    /// gate, same as every other `const` in this file -- no Rust-level
    /// enum for a closed set of one).
    Verify {
        algorithm: String,
    },
    /// Public egress (docs/specs/2026-10-24-v2-public-egress.md): an operator-bounded set of public https hosts the
    /// caller names in the request path. Appended LAST; the schema (which runs first) guarantees an entry matches exactly
    /// one arm, so the order is not load-bearing for correctness.
    Public {
        public: PublicPolicy,
    },
    /// Raw TCP egress (docs/specs/2026-10-26-v2-tcp-entries.md): operator-approved names and/or IPv4 CIDRs on explicit ports,
    /// reachable ONLY by CONNECT (`Catalog::route` never returns it). Appended after `Public`; the schema (which runs first)
    /// guarantees an entry matches exactly one arm.
    Tcp {
        tcp: TcpPolicy,
    },
}

fn default_public_ports() -> Vec<u16> {
    vec![443]
}

/// The `public` arm's policy. Exactly one of a non-empty `hosts` or `any_public: true` (enforced by
/// `Catalog::validate_public_entries`, not the schema, so the message is legible). `ports` defaults to `[443]`.
/// `allow_private_cidrs` has the semantics of the dynamic boundary policy's list but is this entry's own: it can only open
/// private/shared space, never the non-overridable ranges (validated by `validate_ranges`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicPolicy {
    #[serde(default)]
    pub hosts: Vec<String>,
    #[serde(default)]
    pub any_public: bool,
    #[serde(default = "default_public_ports")]
    pub ports: Vec<u16>,
    #[serde(default)]
    pub allow_private_cidrs: Vec<ipnet::Ipv4Net>,
}

/// Why `CatalogEntry::resolve_public_destination` refused a request's `<dns-name>[:port]` path segment. Never surfaced to
/// the client (proxy.rs maps every variant to the same `403 destination not allowed`, logging this detail server-side).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicError {
    /// Not a well-formed `<dns-name>[:port]` segment: IP literal, uppercase, trailing dot, userinfo, `%`, a bad or zero
    /// port, a backslash, an empty segment.
    Malformed,
    /// A valid name the entry's `hosts` do not admit.
    HostNotAllowed,
    /// A valid, admitted name on a port outside the entry's `ports` (an absent `:port` means 443).
    PortNotAllowed,
}

/// The `tcp` arm's policy (T2). At least one of `hosts` / `cidrs` is non-empty (`Catalog::validate_tcp_entries`); `ports` is
/// required, non-empty and has no default. `cidrs` both admits IPv4 literals (T3) and opens private/shared answers at dial
/// time (T4); it does NOT confine `hosts` names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TcpPolicy {
    #[serde(default)]
    pub hosts: Vec<String>,
    #[serde(default)]
    pub cidrs: Vec<ipnet::Ipv4Net>,
    pub ports: Vec<u16>,
}

/// Why `CatalogEntry::tcp_admits` refused an authority. Never surfaced to the client (every refusal is a 403).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TcpError {
    /// Not a strict IPv4 literal inside `cidrs`, and not a DNS name matching `hosts`.
    HostNotAllowed,
    /// Admitted host, but the port is outside `ports`.
    PortNotAllowed,
}

/// The shape-only half of the public path grammar (4.2 steps 1-4): `rest` is `/<dns-name>[:port][/<more>]`, still
/// `/`-prefixed. Returns `(host, port, upstream_path)` with `upstream_path` always `/`-prefixed. No host or port POLICY is
/// applied; `proxy.rs` calls this again after a policy refusal to put the validated name in the audit line.
pub(crate) fn parse_public_target(rest: &str) -> Result<(String, u16, String), PublicError> {
    // `\` is refused here (dynamic::handle does the same; proxy_handler does not): the `url` crate reads it as `/`.
    let Some(trimmed) = rest.strip_prefix('/') else {
        return Err(PublicError::Malformed);
    };
    if rest.contains('\\') {
        return Err(PublicError::Malformed);
    }
    let (dest, path) = match trimmed.split_once('/') {
        Some((dest, more)) => (dest, format!("/{more}")),
        None => (trimmed, "/".to_string()),
    };
    let (host, port) = match dest.split_once(':') {
        None => (dest, 443u16),
        Some((host, port_text)) => {
            // 1-5 ASCII digits only (no `+`); any extra colon (`[::1]:443`) leaves a non-digit port text.
            if port_text.is_empty()
                || port_text.len() > 5
                || !port_text.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(PublicError::Malformed);
            }
            match port_text.parse::<u32>() {
                Ok(n) if (1..=65535).contains(&n) => (host, n as u16),
                _ => return Err(PublicError::Malformed),
            }
        }
    };
    crate::dynamic::validate_host(host).map_err(|_| PublicError::Malformed)?;
    Ok((host.to_string(), port, path))
}

/// Why `CatalogEntry::resolve_range_destination` refused a request's
/// `<ip>:<port>` path segment. Never surfaced to the client directly --
/// `proxy.rs` maps every variant to the same generic wire error, logging
/// this detail server-side only (spec §3's "one generic wire error for
/// every refusal, with the detail logged").
#[derive(Debug)]
pub enum RangeError {
    /// Not a well-formed `<IPv4>:<port>` segment -- missing, not IPv4
    /// (an IPv6 literal included), or a non-numeric port.
    Malformed,
    /// Parsed fine, but outside the entry's approved `cidr`.
    AddressNotInRange,
    /// In range, but the port isn't in the entry's `ports` list.
    PortNotAllowed,
}

/// One brokered upstream. `credential_ref: None` on a `Host` entry makes it
/// a passthrough route (spec §3.1): the broker forwards bytes without ever
/// touching a secret. A `Range` entry (M2d part 3) is never a passthrough --
/// it always requires a capability token naming it, regardless of
/// `credential_ref` -- see `auth_required()`. `base_url_envs` are the env
/// vars a workload's SDK reads to point itself at the broker instead of the
/// real service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub id: String,
    #[serde(flatten)]
    pub destination: Destination,
    #[serde(default)]
    pub scheme: UpstreamScheme,
    #[serde(default)]
    pub position: CredentialPosition,
    #[serde(default)]
    pub base_url_envs: BTreeMap<String, String>,
    #[serde(default)]
    pub credential_ref: Option<SecretRef>,
    /// D3 (docs/specs/2026-09-30-v2-broker-websocket.md, W2): opt-in for
    /// `websocket::handle`'s parallel branch in `BrokerService::call`.
    /// Defaults to `false` (`#[serde(default)]`), so every catalog
    /// written before this field existed keeps deserialising unchanged --
    /// a client-supplied `Upgrade` header can never silently change which
    /// limits apply to an entry the operator never opted in. Host-only
    /// (W3): the JSON schema only permits this key on a Host entry -- a
    /// Range/Tunnel entry naming it fails schema validation before this
    /// field is ever populated. `websocket::handle` additionally
    /// re-checks `entry.destination` at runtime (spec delta 1): a
    /// `Catalog` built directly in Rust, bypassing `from_json`'s schema
    /// gate, could otherwise carry `websocket: true` on a non-Host entry
    /// in memory. Header-position-only (W5): `websocket: true` combined
    /// with `position: body`/`basic` is rejected at catalog load
    /// (`validate_websocket_position` below) -- a WS handshake is a
    /// bodyless GET, so a position that stamps into a form body has
    /// nothing to stamp into. See the D3 spec for the full rationale.
    #[serde(default)]
    pub websocket: bool,
    /// Method and path rules (docs/specs/2026-12-24-v2-task-target-scope.md TS21). Host and Public entries only: the
    /// schema refuses the member on every other arm, because those carry opaque TLS or TCP and the broker never sees a
    /// path. `None` (the default, and never serialised) means every method and path, as before the member existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests: Option<RequestRules>,
}

/// A catalog's `requests` member round-trips in canonical form and is always parsed with the catalog limits. The
/// loader (`Catalog::from_json`) parses each entry's block first, naming the entry in the error.
impl Serialize for RequestRules {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.canonical_json().serialize(s)
    }
}

impl<'de> Deserialize<'de> for RequestRules {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = serde_json::Value::deserialize(d)?;
        RequestRules::parse(&v, &RuleLimits::catalog(), "request rules")
            .map_err(serde::de::Error::custom)
    }
}

impl CatalogEntry {
    /// Whether this entry carries method and path rules (so the request hygiene refusals apply to it).
    pub fn has_rules(&self) -> bool {
        self.requests.is_some()
    }

    /// Whether a request to this entry must carry a verified capability
    /// token naming it. Deliberately computed, never a JSON field (spec
    /// E4): a `Range` always requires one (an untokened range would grant
    /// it to every workload that can reach the broker), and a `Host`
    /// requires one exactly when it has a `credential_ref` -- unchanged
    /// from before this feature existed. A `Verify` entry's
    /// `credential_ref` is always `Some` per schema (`required:
    /// ["credential_ref"]` on its `oneOf` arm), so this is already `true`
    /// for it with zero code change here -- `/verify/{entry_id}`
    /// (proxy.rs) is the handler that actually enforces it. A `Public` entry always requires one too -- without it a
    /// credential-less public entry would be an unauthenticated open egress (F6). A `Tcp` entry always requires one too (it is never
    /// routed; this fails closed).
    pub fn auth_required(&self) -> bool {
        self.credential_ref.is_some()
            || matches!(
                self.destination,
                Destination::Range { .. } | Destination::Public { .. } | Destination::Tcp { .. }
            )
    }

    /// Host then port policy of a `Public` entry, the ONE definition path mode and CONNECT share. Panics on a non-Public
    /// entry (callers branch on `destination` first). `host` must already be `validate_host`-clean (callers validate first):
    /// under `any_public` no DNS-name check happens here.
    pub(crate) fn public_admits(&self, host: &str, port: u16) -> Result<(), PublicError> {
        let Destination::Public { public } = &self.destination else {
            panic!("public_admits called on non-Public entry '{}'", self.id);
        };
        if !(public.any_public || crate::service_policy::host_matches_patterns(&public.hosts, host))
        {
            return Err(PublicError::HostNotAllowed);
        }
        if !public.ports.contains(&port) {
            return Err(PublicError::PortNotAllowed);
        }
        Ok(())
    }

    /// Host then port policy of a `Tcp` entry (T3), the ONE definition CONNECT and the Tunnel-shadow validation share. Panics
    /// on a non-Tcp entry. `host` is the `normalize_authority` output. A strict IPv4 literal is admitted by `cidrs`; anything
    /// else must be a DNS name matching `hosts` (`host_matches_patterns` refuses every non-name, so `127.1`, `0x7f.1` and
    /// `010.0.0.1` fail here). Host is checked before port, as `public_admits`.
    pub(crate) fn tcp_admits(&self, host: &str, port: u16) -> Result<(), TcpError> {
        let Destination::Tcp { tcp } = &self.destination else {
            panic!("tcp_admits called on non-Tcp entry '{}'", self.id);
        };
        let host_ok = match crate::public::parse_ipv4_literal(host) {
            Some(ip) => tcp.cidrs.iter().any(|n| n.contains(&ip)),
            None => crate::service_policy::host_matches_patterns(&tcp.hosts, host),
        };
        if !host_ok {
            return Err(TcpError::HostNotAllowed);
        }
        if !tcp.ports.contains(&port) {
            return Err(TcpError::PortNotAllowed);
        }
        Ok(())
    }

    /// For a `Public` entry, parses `rest` (the path `Catalog::route` split off after the entry id, `/`-prefixed) as
    /// `/<dns-name>[:port][/<more>]` and applies the entry's host and port policy, in that order (shape, host, port) so a
    /// wrong host never leaks whether the port was fine. Returns `(host, port, upstream_path)`.
    ///
    /// Panics on a non-Public entry: the production call path branches on `self.destination` first, as for Range.
    pub fn resolve_public_destination(
        &self,
        rest: &str,
    ) -> Result<(String, u16, String), PublicError> {
        let Destination::Public { .. } = &self.destination else {
            panic!(
                "resolve_public_destination called on non-Public entry '{}'",
                self.id
            );
        };
        let (host, port, path) = parse_public_target(rest)?;
        self.public_admits(&host, port)?;
        Ok((host, port, path))
    }

    /// For a `Range` entry, parses and validates the leading `<IPv4>:<port>`
    /// segment of `rest` (the path `Catalog::route` already split off after
    /// the entry id, still `/`-prefixed) against this entry's `cidr` and
    /// `ports` (spec E5/E7). Returns the resolved address, port, and
    /// whatever path segment follows -- `/`-prefixed, ready to use as the
    /// upstream path.
    ///
    /// Panics in two cases, both preconditions the production call path
    /// guarantees and neither reachable from a request:
    /// - called on a `Host` entry: callers must branch on `self.destination`
    ///   first, exactly as `proxy_handler` does;
    /// - `self.destination`'s `cidr` isn't a parseable IPv4 CIDR: safe only
    ///   because the only public way to reach a servable entry at all is
    ///   through `ServableCatalog`, which `Catalog::into_servable` hands out
    ///   only after `validate_ranges` has already parsed (and validated)
    ///   every `Range` entry's `cidr` -- see the module doc's Ruling 1. A
    ///   `Catalog` built directly (as every test in this file does) skips
    ///   that check and must not call this method with an unvalidated cidr.
    pub fn resolve_range_destination(
        &self,
        rest: &str,
    ) -> Result<(std::net::Ipv4Addr, u16, String), RangeError> {
        let Destination::Range { cidr, ports } = &self.destination else {
            panic!(
                "resolve_range_destination called on non-Range entry '{}'",
                self.id
            );
        };
        let trimmed = rest.strip_prefix('/').unwrap_or(rest);
        let (dest, path_rest) = trimmed.split_once('/').unwrap_or((trimmed, ""));
        let (addr_str, port_str) = dest.split_once(':').ok_or(RangeError::Malformed)?;
        // IPv4-only by construction: `Ipv4Addr::from_str` rejects an IPv6
        // literal and a hostname alike, so no separate IPv6 check is needed
        // (spec E7).
        let addr: std::net::Ipv4Addr = addr_str.parse().map_err(|_| RangeError::Malformed)?;
        let port: u16 = port_str.parse().map_err(|_| RangeError::Malformed)?;
        let net: ipnet::Ipv4Net = cidr
            .parse()
            .expect("cidr was validated as a parseable IPv4Net at catalog load time");
        if !net.contains(&addr) {
            return Err(RangeError::AddressNotInRange);
        }
        if !ports.contains(&port) {
            return Err(RangeError::PortNotAllowed);
        }
        Ok((addr, port, format!("/{path_rest}")))
    }
}

/// Ruling 1, pinned as a compile-fail doctest (run by `cargo test`, not
/// just read by a human): `route` is not part of `Catalog`'s public API,
/// so nothing outside this module -- including `kubeclaw-broker`'s own
/// proxy handler and binary -- can route a request against an unvalidated
/// catalog. The only way to route at all is `ServableCatalog::route`,
/// reachable only via `Catalog::into_servable`.
///
/// ```compile_fail
/// let catalog = kubeclaw_broker::Catalog::default();
/// catalog.route("/x"); // E0599: no method named `route` found for struct `Catalog`
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
    pub entries: Vec<CatalogEntry>,
}

/// The property names allowed on a catalog entry, across both `oneOf`
/// branches of the schema (Host: `host`+`port`; Range: `cidr`+`ports`).
/// Used only to build operator-facing error messages -- this does not
/// reimplement schema validation, it just explains a validation failure
/// the schema already caught.
const HOST_ONLY_KEYS: &[&str] = &["host", "port"];
const RANGE_ONLY_KEYS: &[&str] = &["cidr", "ports"];
const TUNNEL_ONLY_KEYS: &[&str] = &["tunnel_host", "tunnel_port"];
const PUBLIC_ONLY_KEYS: &[&str] = &["public"];
const TCP_ONLY_KEYS: &[&str] = &["tcp"];
const CATALOG_ENTRY_ALLOWED_KEYS: &[&str] = &[
    "id",
    "host",
    "port",
    "cidr",
    "ports",
    "tunnel_host",
    "tunnel_port",
    "algorithm",
    "scheme",
    "position",
    "base_url_envs",
    "credential_ref",
    "websocket",
    "public",
    "tcp",
    "requests",
];

/// Builds a precise, operator-facing message for the two catalog schema
/// failures that matter in practice (a mixed-shape entry, an entry naming a
/// key from neither shape) by inspecting the entry the raw schema error
/// pointed at. Returns `None` -- and the caller falls back to the raw
/// schema error -- for anything it can't confidently explain: an entry with
/// no (string) `id`, a pointer that doesn't resolve, or any other kind of
/// schema failure (e.g. a missing required field).
fn legible_catalog_entry_error(v: &serde_json::Value, pointer: &str) -> Option<String> {
    let entry = v.pointer(pointer)?.as_object()?;
    let id = entry.get("id")?.as_str()?;

    if entry.contains_key("requests")
        && !entry.contains_key("public")
        && !HOST_ONLY_KEYS.iter().any(|k| entry.contains_key(*k))
    {
        return Some(format!(
            "catalog entry {id:?} sets requests, which only a Host or a Public entry may carry (other entries are opaque to the broker)"
        ));
    }

    if TCP_ONLY_KEYS.iter().any(|k| entry.contains_key(*k)) {
        if entry.contains_key("credential_ref") {
            return Some(format!(
                "entry '{id}': a tcp entry carries no credential_ref (the stream is opaque; nothing is stamped)"
            ));
        }
        let other_fields: Vec<&str> = HOST_ONLY_KEYS
            .iter()
            .chain(RANGE_ONLY_KEYS)
            .chain(TUNNEL_ONLY_KEYS)
            .chain(PUBLIC_ONLY_KEYS)
            .chain(
                [
                    "algorithm",
                    "base_url_envs",
                    "scheme",
                    "position",
                    "websocket",
                ]
                .iter(),
            )
            .filter(|k| entry.contains_key(**k))
            .copied()
            .collect();
        if !other_fields.is_empty() {
            return Some(format!(
                "catalog entry {id:?} mixes the tcp field with other destination fields ({}); a tcp entry carries only id and tcp",
                other_fields.join(", ")
            ));
        }
    }

    if PUBLIC_ONLY_KEYS.iter().any(|k| entry.contains_key(*k)) {
        if entry.contains_key("credential_ref") {
            return Some(format!(
                "entry '{id}': a public entry carries no credential_ref (nothing is stamped toward a public host)"
            ));
        }
        let other_fields: Vec<&str> = HOST_ONLY_KEYS
            .iter()
            .chain(RANGE_ONLY_KEYS)
            .chain(TUNNEL_ONLY_KEYS)
            .chain(["algorithm"].iter())
            .filter(|k| entry.contains_key(**k))
            .copied()
            .collect();
        if !other_fields.is_empty() {
            return Some(format!(
                "catalog entry {id:?} mixes the public field with other destination fields ({}); a public entry carries only id, public and base_url_envs",
                other_fields.join(", ")
            ));
        }
    }

    let has_host_field = HOST_ONLY_KEYS.iter().any(|k| entry.contains_key(*k));
    let has_range_field = RANGE_ONLY_KEYS.iter().any(|k| entry.contains_key(*k));
    if has_host_field && has_range_field {
        let host_fields: Vec<_> = HOST_ONLY_KEYS
            .iter()
            .filter(|k| entry.contains_key(**k))
            .copied()
            .collect();
        let range_fields: Vec<_> = RANGE_ONLY_KEYS
            .iter()
            .filter(|k| entry.contains_key(**k))
            .copied()
            .collect();
        return Some(format!(
            "catalog entry {id:?} mixes Host fields ({}) with Range fields ({}); an entry must be either a Host entry (host+port) or a Range entry (cidr+ports), not both",
            host_fields.join(", "),
            range_fields.join(", "),
        ));
    }

    if let Some(unknown_key) = entry
        .keys()
        .find(|k| !CATALOG_ENTRY_ALLOWED_KEYS.contains(&k.as_str()))
    {
        return Some(format!(
            "catalog entry {id:?} sets unknown field {unknown_key:?}, which belongs to neither the Host nor the Range shape",
        ));
    }

    None
}

/// The `id` of the entry a schema pointer such as `/entries/3/requests` lies in, if it has one.
fn entry_id_at<'a>(v: &'a serde_json::Value, pointer: &str) -> Option<&'a str> {
    let mut parts = pointer.split('/').skip(1);
    let (first, index) = (parts.next()?, parts.next()?);
    if first != "entries" {
        return None;
    }
    v.get("entries")?
        .get(index.parse::<usize>().ok()?)?
        .get("id")?
        .as_str()
}

/// Parse every entry's `requests` block with the shared rule parser (path grammar, byte and count limits, methods), so
/// a bad rule fails the load naming the entry. The schema has already fixed the block's shape and the entry kinds.
fn validate_request_rules(v: &serde_json::Value) -> anyhow::Result<()> {
    let entries = v.get("entries").and_then(|e| e.as_array());
    for entry in entries.into_iter().flatten() {
        let Some(block) = entry.get("requests") else {
            continue;
        };
        let id = entry.get("id").and_then(|i| i.as_str()).unwrap_or("?");
        RequestRules::parse(
            block,
            &RuleLimits::catalog(),
            &format!("catalog entry {id:?}"),
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    }
    Ok(())
}

/// Catalog-load checks on `position`. A named header must clear the reserved-header list (the schema pins only charset
/// and length). D3 W5: a WS handshake is a bodyless GET, so `Body`/`Basic`/`JsonBody` positions (which stamp into a
/// body) are meaningless for a `websocket: true` entry; fail closed at load rather than no-op or error at request time.
fn validate_websocket_position(catalog: &Catalog) -> anyhow::Result<()> {
    for entry in &catalog.entries {
        if let CredentialPosition::NamedHeader { name } = &entry.position {
            if !crate::dynamic::header_name_allowed_for_auth(name) {
                anyhow::bail!(
                    "catalog entry {:?} names header {name:?} as its credential position; that header is reserved and \
                     cannot carry a credential",
                    entry.id
                );
            }
        }
        if entry.websocket
            && !matches!(
                entry.position,
                CredentialPosition::Header
                    | CredentialPosition::NamedHeader { .. }
                    | CredentialPosition::Query { .. }
            )
        {
            anyhow::bail!(
                "catalog entry {:?} sets websocket: true with a body/basic/json_body credential position; a WebSocket \
                 handshake carries no body, so a websocket entry may only use position: header, a named header or a \
                 query parameter (or omit position, which defaults to header)",
                entry.id
            );
        }
    }
    Ok(())
}

/// Loopback, link-local (which includes the cloud metadata address
/// 169.254.169.254), unspecified, multicast and broadcast (spec E6, "tier
/// one"). No operator setting can widen this list -- it is not read from
/// any env var or catalog field.
fn non_overridable_deny_list() -> Vec<ipnet::Ipv4Net> {
    vec![
        "127.0.0.0/8".parse().unwrap(),
        "169.254.0.0/16".parse().unwrap(),
        "0.0.0.0/32".parse().unwrap(),
        "224.0.0.0/4".parse().unwrap(),
        "255.255.255.255/32".parse().unwrap(),
    ]
}

/// Builds the mandatory deny-list: the five non-overridable networks, every
/// network in `internal_ranges`, and `api_server` if given. The single place
/// this list is assembled -- both `ipv4_is_denied` (a single resolved
/// address, checked one way) and `validate_ranges` (a whole declared CIDR,
/// checked both ways) call this rather than each building their own copy.
pub(crate) fn deny_list(
    internal_ranges: &[ipnet::Ipv4Net],
    api_server: Option<std::net::Ipv4Addr>,
) -> Vec<ipnet::Ipv4Net> {
    let mut denied = non_overridable_deny_list();
    denied.extend(internal_ranges.iter().copied());
    if let Some(api) = api_server {
        denied.push(ipnet::Ipv4Net::new(api, 32).expect("a /32 prefix length is always valid"));
    }
    denied
}

/// Whether a single resolved IPv4 address falls inside the mandatory
/// deny-list: the five non-overridable networks, every network in
/// `internal_ranges`, and `api_server` if given. Shared by
/// `validate_ranges` (a `Range` entry's whole declared CIDR, checked both
/// ways) and, from Task 3 on, the connect handler's per-resolved-address
/// check (a single address, checked one way -- containment, never
/// enclosure, since a `/32` cannot enclose anything) -- see the module doc
/// and this plan's "Spec deltas" #6 for why one shared list-builder matters.
pub fn ipv4_is_denied(
    addr: std::net::Ipv4Addr,
    internal_ranges: &[ipnet::Ipv4Net],
    api_server: Option<std::net::Ipv4Addr>,
) -> bool {
    deny_list(internal_ranges, api_server)
        .iter()
        .any(|d| d.contains(&addr))
}

impl Catalog {
    /// Parses and validates operator-authored catalog JSON. Validation runs
    /// against the schema owned by kubeclaw-proto (Task 3) *before* serde
    /// ever touches the data, so a malformed catalog on disk fails with a
    /// schema error naming the bad field, not a generic deserialize panic
    /// four call frames inside the reverse proxy at request time.
    ///
    /// The raw schema error just says an entry didn't match the `oneOf` --
    /// true but useless to an operator. For the two failure modes that
    /// matter (a mixed-shape entry, an entry naming a key from neither
    /// shape) `legible_catalog_entry_error` builds a message naming the
    /// entry's `id` and the offending field(s); anything else falls back to
    /// the raw schema error.
    ///
    /// Deliberately does **not** run `validate_ranges` -- this constructor
    /// takes only the JSON on disk, not the operator-environment input
    /// (`KUBECLAW_INTERNAL_RANGES`, `KUBERNETES_SERVICE_HOST`) that check
    /// needs, and a `Host`-only catalog must stay loadable with zero new
    /// ceremony. What `from_json` alone can never do is *serve* a request:
    /// see `into_servable` and the module doc for why.
    pub fn from_json(v: &serde_json::Value) -> anyhow::Result<Catalog> {
        if let Err(e) = kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::Catalog, v) {
            let message = legible_catalog_entry_error(v, &e.pointer).unwrap_or_else(|| {
                let named = entry_id_at(v, &e.pointer)
                    .map(|id| format!(" (entry {id:?})"))
                    .unwrap_or_default();
                format!("catalog failed schema validation: {e}{named}")
            });
            return Err(anyhow::anyhow!(message));
        }
        validate_request_rules(v)?;
        let catalog: Catalog = serde_json::from_value(v.clone())?;
        validate_websocket_position(&catalog)?;
        catalog.validate_public_entries()?;
        catalog.validate_tcp_entries()?;
        Ok(catalog)
    }

    /// Splits `/<catalog-entry-id>/<upstream-path>` into the matching entry
    /// and the path to forward upstream. This is the routing convention
    /// every workload SDK is pointed at via `base_url_envs`:
    /// `route("/anthropic/v1/messages")` -> `(anthropic entry, "/v1/messages")`.
    ///
    /// **Not `pub`.** This is Ruling 1's type-system half: nothing outside
    /// this module can route a request against a `Catalog` whose `Range`
    /// entries have not passed `validate_ranges`, no matter how a future
    /// binary is wired, because nothing outside this module can even name
    /// this method. The only publicly reachable route is
    /// `ServableCatalog::route`, below.
    fn route(&self, path: &str) -> Option<(&CatalogEntry, String)> {
        let trimmed = path.strip_prefix('/').unwrap_or(path);
        let (id, rest) = trimmed.split_once('/').unwrap_or((trimmed, ""));
        // T1: a Tcp entry is CONNECT-only; its id answers like an unknown id.
        let entry = self
            .entries
            .iter()
            .find(|e| e.id == id && !matches!(e.destination, Destination::Tcp { .. }))?;
        Some((entry, format!("/{rest}")))
    }

    /// Validates every `Range` entry's `cidr` against the mandatory
    /// deny-list (spec E6): five non-overridable networks, every network in
    /// `internal_ranges` (the operator's `KUBECLAW_INTERNAL_RANGES`), and
    /// `api_server` (this cluster's own API server address, from
    /// `KUBERNETES_SERVICE_HOST`) if given. Rejection is bidirectional
    /// containment -- refused whether the `Range` nests inside a denied
    /// block or strictly encloses one. For two CIDR blocks these are the
    /// only two ways they can overlap at all (a CIDR block's binary-trie
    /// structure means partial, non-nesting overlap is impossible), so
    /// `a.contains(b) || b.contains(a)` is a *complete* overlap check.
    ///
    /// Fails closed: if any entry is a `Range` and `internal_ranges` is
    /// empty, this errors without checking anything else -- a missing
    /// declaration is never read as "nothing to protect" (spec E6).
    ///
    /// Every `Range` entry in this catalog, in order. Private: the single
    /// definition of "is this entry a Range" that `has_range_entries` and
    /// `validate_ranges` both build on, so the two can never independently
    /// drift -- see `has_range_entries`'s doc for why that matters.
    fn range_entries(&self) -> Vec<&CatalogEntry> {
        self.entries
            .iter()
            .filter(|e| matches!(e.destination, Destination::Range { .. }))
            .collect()
    }

    /// Whether this catalog has at least one `Range` entry -- the
    /// predicate spec E6 hangs the mandatory `KUBECLAW_INTERNAL_RANGES`/
    /// `KUBERNETES_SERVICE_HOST` requirement on. `pub` so a caller outside
    /// this module (`kubeclaw-broker.rs`'s `main()`, deciding whether a
    /// present-but-unparseable `KUBERNETES_SERVICE_HOST` must fail
    /// startup) computes exactly the same thing `validate_ranges` does
    /// below, instead of hand-copying a `matches!(.., Destination::Range
    /// { .. })` check into another crate -- two independently typed copies
    /// of the same match only agree because they were written identically,
    /// and a future third `Destination` variant that should gate this
    /// could silently update one site and not the other.
    pub fn has_range_entries(&self) -> bool {
        !self.range_entries().is_empty()
    }

    /// Whether this catalog has at least one `Public` entry. Beside `has_range_entries`; the binary and `validate_ranges`
    /// both go through `needs_internal_ranges` so the two cannot drift.
    pub fn has_public_entries(&self) -> bool {
        self.entries
            .iter()
            .any(|e| matches!(e.destination, Destination::Public { .. }))
    }

    /// Whether this catalog has at least one `Tcp` entry.
    pub fn has_tcp_entries(&self) -> bool {
        self.entries
            .iter()
            .any(|e| matches!(e.destination, Destination::Tcp { .. }))
    }

    /// The single predicate for "this catalog needs `KUBECLAW_INTERNAL_RANGES` (and a resolvable API server address)":
    /// a Range, public or tcp entry.
    pub fn needs_internal_ranges(&self) -> bool {
        self.has_range_entries() || self.has_public_entries() || self.has_tcp_entries()
    }

    /// Rust-side validation of every `tcp` entry (T2, T3, T6). Every error is prefixed `entry '<id>': `. The cidr/deny-list
    /// overlap needs the internal ranges and is checked in `validate_ranges`.
    fn validate_tcp_entries(&self) -> anyhow::Result<()> {
        for entry in &self.entries {
            let Destination::Tcp { tcp } = &entry.destination else {
                continue;
            };
            let id = &entry.id;
            if tcp.hosts.is_empty() && tcp.cidrs.is_empty() {
                anyhow::bail!("entry '{id}': tcp entry must set a non-empty hosts or cidrs");
            }
            if tcp.hosts.iter().any(|h| h == "*") {
                anyhow::bail!(
                    "entry '{id}': host pattern '*' is not allowed in tcp hosts; name the hosts"
                );
            }
            for pattern in &tcp.hosts {
                crate::service_policy::validate_pattern(pattern)
                    .map_err(|e| anyhow::anyhow!("entry '{id}': {e}"))?;
            }
            if tcp.ports.is_empty() {
                anyhow::bail!("entry '{id}': tcp ports must not be empty");
            }
            if tcp.ports.contains(&0) {
                anyhow::bail!("entry '{id}': tcp ports must be in 1..=65535");
            }
            // T6: CONNECT matches Tunnel entries first, so a tcp entry admitting a Tunnel authority would be silently shadowed.
            for other in &self.entries {
                let Destination::Tunnel {
                    tunnel_host,
                    tunnel_port,
                } = &other.destination
                else {
                    continue;
                };
                let host = tunnel_host
                    .strip_suffix('.')
                    .unwrap_or(tunnel_host)
                    .to_ascii_lowercase();
                if entry.tcp_admits(&host, *tunnel_port).is_ok() {
                    anyhow::bail!(
                        "entry '{id}': tcp entry admits {host}:{tunnel_port}, the authority of tunnel entry '{}'; CONNECT matches \
                         the tunnel first, so this entry would be shadowed -- narrow its hosts, cidrs or ports",
                        other.id
                    );
                }
            }
        }
        Ok(())
    }

    /// Rust-side validation of every `public` entry (4.1): exactly one of non-empty `hosts` / `any_public`, no bare `*` in
    /// `hosts` (checked BEFORE `validate_pattern`, which accepts `*`), every pattern valid, ports in 1..=65535. Every error
    /// is prefixed `entry '<id>': `. `allow_private_cidrs` needs the internal ranges and is checked in `validate_ranges`.
    fn validate_public_entries(&self) -> anyhow::Result<()> {
        for entry in &self.entries {
            let Destination::Public { public } = &entry.destination else {
                continue;
            };
            let id = &entry.id;
            match (public.hosts.is_empty(), public.any_public) {
                (true, false) => anyhow::bail!(
                    "entry '{id}': public entry must set a non-empty hosts or any_public: true"
                ),
                (false, true) => anyhow::bail!(
                    "entry '{id}': public entry sets both hosts and any_public: true; choose one"
                ),
                _ => {}
            }
            if public.hosts.iter().any(|h| h == "*") {
                anyhow::bail!(
                    "entry '{id}': host pattern '*' is not allowed in hosts; use any_public: true"
                );
            }
            for pattern in &public.hosts {
                crate::service_policy::validate_pattern(pattern)
                    .map_err(|e| anyhow::anyhow!("entry '{id}': {e}"))?;
            }
            if public.ports.is_empty() {
                anyhow::bail!("entry '{id}': public ports must not be empty");
            }
            if public.ports.contains(&0) {
                anyhow::bail!("entry '{id}': public ports must be in 1..=65535");
            }
        }
        Ok(())
    }

    /// Kept `pub` and standalone (not folded into `into_servable`) so a
    /// unit test can exercise the check itself, in isolation, against a
    /// `Catalog` built directly as a plain Rust value -- exactly what the
    /// tests below do. The fail-closed *serving* guarantee doesn't come
    /// from this method being called; it comes from `route` not being
    /// `pub` and `into_servable` being the only way to a `ServableCatalog`.
    pub fn validate_ranges(
        &self,
        internal_ranges: &[ipnet::Ipv4Net],
        api_server: Option<std::net::Ipv4Addr>,
    ) -> anyhow::Result<()> {
        if !self.needs_internal_ranges() {
            return Ok(());
        }
        if internal_ranges.is_empty() {
            anyhow::bail!(
                "catalog contains a Range, public or tcp entry but KUBECLAW_INTERNAL_RANGES is unset or empty \
                 -- refusing to start without a declared cluster range to protect"
            );
        }
        let range_entries = self.range_entries();

        let denied = deny_list(internal_ranges, api_server);

        for entry in range_entries {
            let Destination::Range { cidr, .. } = &entry.destination else {
                unreachable!("filtered to Range entries above")
            };
            let net: ipnet::Ipv4Net = cidr.parse().map_err(|e| {
                anyhow::anyhow!(
                    "entry '{}': cidr '{cidr}' is not a valid IPv4 CIDR: {e}",
                    entry.id
                )
            })?;
            for d in &denied {
                if net.contains(d) || d.contains(&net) {
                    anyhow::bail!(
                        "entry '{}': range {net} overlaps denied range {d} -- refusing to load",
                        entry.id
                    );
                }
            }
        }
        for entry in &self.entries {
            if let Destination::Public { public } = &entry.destination {
                crate::dynamic::validate_allow_private_cidrs(
                    &public.allow_private_cidrs,
                    internal_ranges,
                    api_server,
                )
                .map_err(|e| anyhow::anyhow!("entry '{}': {e}", entry.id))?;
            }
        }
        // T5: a tcp cidr follows the Range rule (bidirectional overlap with the deny-list), plus "this network" 0.0.0.0/8, which
        // the dial filter always denies. Public cidrs are allowed, so validate_allow_private_cidrs (private space only) is not used.
        let mut tcp_denied = denied.clone();
        tcp_denied.push("0.0.0.0/8".parse().expect("a valid CIDR"));
        for entry in &self.entries {
            if let Destination::Tcp { tcp } = &entry.destination {
                for net in &tcp.cidrs {
                    for d in &tcp_denied {
                        if net.contains(d) || d.contains(net) {
                            anyhow::bail!(
                                "entry '{}': tcp cidr {net} overlaps denied range {d} -- refusing to load",
                                entry.id
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// The **only** way to obtain a `ServableCatalog` (Ruling 1): runs
    /// `validate_ranges` against the deny-list and, only on success, wraps
    /// `self`. On a `Host`-only catalog this always succeeds -- there is no
    /// new ceremony for the common case, since `validate_ranges`
    /// short-circuits to `Ok(())` when there are no `Range` entries to
    /// check.
    pub fn into_servable(
        self,
        internal_ranges: &[ipnet::Ipv4Net],
        api_server: Option<std::net::Ipv4Addr>,
    ) -> anyhow::Result<ServableCatalog> {
        self.validate_ranges(internal_ranges, api_server)?;
        Ok(ServableCatalog(self))
    }
}

/// A `Catalog` whose `Range` entries have passed `validate_ranges`. This is
/// the type the proxy holds and routes against -- see the module doc and
/// Ruling 1: `Catalog::route` is private, so a `Range` entry can only ever
/// be reached through here, and the only constructor is
/// `Catalog::into_servable`, which cannot be skipped.
///
/// The wrapped `Catalog` is a private tuple field (not `pub`): a
/// `ServableCatalog` cannot be built any other way, e.g. by naming the
/// tuple constructor from outside this module with an unvalidated
/// `Catalog` -- that constructor simply isn't visible there either.
#[derive(Debug)]
pub struct ServableCatalog(Catalog);

impl ServableCatalog {
    /// See `Catalog::route`. Identical behavior; the only difference is
    /// that reaching this method at all proves `validate_ranges` already
    /// ran and passed for every `Range` entry in `self.0`.
    pub fn route(&self, path: &str) -> Option<(&CatalogEntry, String)> {
        self.0.route(path)
    }

    /// A read-only view of every entry, for `connect.rs`'s
    /// `find_tunnel_entry` (Task 3): a CONNECT authority is matched by
    /// exact string equality against every `Tunnel` entry (T14), which
    /// needs to scan the whole catalog rather than route by id/path the
    /// way an ordinary HTTP request does. `self.0.entries` stays a private
    /// field -- this is a read-only slice, not a way to reconstruct or
    /// mutate a `Catalog` from outside this module.
    pub(crate) fn entries(&self) -> &[CatalogEntry] {
        &self.0.entries
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_catalog_json() -> serde_json::Value {
        json!({
            "entries": [
                {
                    "id": "anthropic",
                    "host": "api.anthropic.com",
                    "port": 443,
                    "position": "header",
                    "base_url_envs": { "ANTHROPIC_BASE_URL": "http://broker/anthropic" },
                    "credential_ref": { "kind": "Secret", "name": "anthropic-key", "key": "api-key" }
                },
                {
                    "id": "web",
                    "host": "example.com",
                    "port": 443,
                    "position": "header",
                    "base_url_envs": {}
                }
            ]
        })
    }

    fn one_host_entry(position: serde_json::Value, websocket: bool) -> serde_json::Value {
        let mut e = json!({
            "id": "e1", "host": "api.example.com", "port": 443, "position": position, "base_url_envs": {},
            "credential_ref": { "kind": "Secret", "name": "s", "key": "k" }
        });
        if websocket {
            e["websocket"] = json!(true);
        }
        json!({ "entries": [e] })
    }

    #[test]
    fn every_position_round_trips() {
        for (j, want) in [
            (json!("header"), CredentialPosition::Header),
            (
                json!({"type":"header","name":"X-Subscription-Token"}),
                CredentialPosition::NamedHeader {
                    name: "X-Subscription-Token".into(),
                },
            ),
            (
                json!({"type":"query","param":"api_key"}),
                CredentialPosition::Query {
                    param: "api_key".into(),
                },
            ),
            (
                json!({"type":"json_body","field":"api_key"}),
                CredentialPosition::JsonBody {
                    field: "api_key".into(),
                },
            ),
            (
                json!({"type":"body","field":"f"}),
                CredentialPosition::Body { field: "f".into() },
            ),
            (
                json!({"type":"basic","username_field":"u"}),
                CredentialPosition::Basic {
                    username_field: "u".into(),
                },
            ),
        ] {
            let got: CredentialPosition = serde_json::from_value(j.clone()).unwrap();
            assert_eq!(got, want);
            assert_eq!(serde_json::to_value(&got).unwrap(), j);
        }
    }

    #[test]
    fn unknown_or_incomplete_positions_are_refused() {
        for bad in [
            json!("bearer"),
            json!("Header"),
            json!({"type":"cookie","name":"x"}),
            json!({"type":"header"}),
            json!({"type":"query"}),
            json!({"type":"json_body"}),
            json!({"type":"future_kind","name":"x"}),
        ] {
            assert!(
                serde_json::from_value::<CredentialPosition>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn catalog_load_accepts_the_new_positions_and_refuses_bad_names() {
        for ok in [
            json!({"type":"header","name":"X-Subscription-Token"}),
            json!({"type":"query","param":"api_key"}),
            json!({"type":"json_body","field":"a.b-c_d"}),
        ] {
            assert!(
                Catalog::from_json(&one_host_entry(ok.clone(), false)).is_ok(),
                "{ok}"
            );
        }
        for bad in [
            json!({"type":"header","name":""}),
            json!({"type":"header","name":"bad name"}),
            json!({"type":"header","name":"a_b"}),
            json!({"type":"header","name":"a".repeat(65)}),
            json!({"type":"header","name":"Host"}),
            json!({"type":"header","name":"Cookie"}),
            json!({"type":"header","name":"Proxy-Authorization"}),
            json!({"type":"header","name":"x-kubeclaw-token"}),
            json!({"type":"header","name":"Transfer-Encoding"}),
            json!({"type":"query","param":""}),
            json!({"type":"query","param":"a b"}),
            json!({"type":"query","param":"a=b"}),
            json!({"type":"query","param":"a".repeat(65)}),
            json!({"type":"query","extra":1,"param":"x"}),
            json!({"type":"json_body","field":""}),
            json!({"type":"json_body","field":"a/b"}),
        ] {
            assert!(
                Catalog::from_json(&one_host_entry(bad.clone(), false)).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn websocket_entries_allow_header_named_header_and_query_only() {
        assert!(Catalog::from_json(&one_host_entry(json!("header"), true)).is_ok());
        assert!(Catalog::from_json(&one_host_entry(
            json!({"type":"header","name":"X-Token"}),
            true
        ))
        .is_ok());
        assert!(Catalog::from_json(&one_host_entry(
            json!({"type":"query","param":"token"}),
            true
        ))
        .is_ok());
        for bad in [
            json!({"type":"json_body","field":"f"}),
            json!({"type":"body","field":"f"}),
            json!({"type":"basic","username_field":"u"}),
        ] {
            assert!(
                Catalog::from_json(&one_host_entry(bad.clone(), true)).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn parses_a_valid_catalog() {
        let catalog =
            Catalog::from_json(&sample_catalog_json()).expect("valid catalog should parse");
        assert_eq!(catalog.entries.len(), 2);
        assert_eq!(catalog.entries[0].id, "anthropic");
        assert_eq!(catalog.entries[0].position, CredentialPosition::Header);
        assert!(catalog.entries[0].credential_ref.is_some());
    }

    #[test]
    fn an_entry_with_no_credential_ref_is_a_passthrough_route() {
        let catalog = Catalog::from_json(&sample_catalog_json()).unwrap();
        let web = catalog.entries.iter().find(|e| e.id == "web").unwrap();
        assert!(web.credential_ref.is_none());
    }

    #[test]
    fn route_splits_the_catalog_id_from_the_upstream_path() {
        let catalog = Catalog::from_json(&sample_catalog_json()).unwrap();
        let (entry, upstream_path) = catalog
            .route("/anthropic/v1/messages")
            .expect("should match");
        assert_eq!(entry.id, "anthropic");
        assert_eq!(upstream_path, "/v1/messages");
    }

    #[test]
    fn route_returns_none_for_an_uncatalogued_id() {
        let catalog = Catalog::from_json(&sample_catalog_json()).unwrap();
        assert!(catalog.route("/not-in-catalog/v1/messages").is_none());
    }

    #[test]
    fn from_json_rejects_a_catalog_missing_a_required_field() {
        let bad = json!({ "entries": [ { "id": "anthropic" } ] });
        assert!(Catalog::from_json(&bad).is_err());
    }

    #[test]
    fn an_entry_omitting_scheme_defaults_to_https() {
        // Backward compatibility guarantee: every catalog written before
        // `scheme` existed, and every existing test fixture, must keep
        // behaving exactly as before. If a later refactor ever flips the
        // default, this is the test that must fail.
        let catalog = Catalog::from_json(&sample_catalog_json()).unwrap();
        let anthropic = catalog
            .entries
            .iter()
            .find(|e| e.id == "anthropic")
            .unwrap();
        assert_eq!(anthropic.scheme, UpstreamScheme::Https);
    }

    #[test]
    fn an_entry_with_scheme_http_is_honoured() {
        let json = json!({
            "entries": [
                {
                    "id": "internal",
                    "host": "internal-svc.cluster.local",
                    "port": 8080,
                    "scheme": "http",
                    "position": "header",
                    "base_url_envs": {}
                }
            ]
        });
        let catalog = Catalog::from_json(&json).expect("valid catalog should parse");
        let internal = catalog.entries.iter().find(|e| e.id == "internal").unwrap();
        assert_eq!(internal.scheme, UpstreamScheme::Http);
    }

    #[test]
    fn a_mixed_shape_entry_error_names_the_entry_id_and_both_conflicting_fields() {
        let bad = json!({"entries":[{"id":"mixed","host":"example.com","port":443,
                                     "cidr":"10.0.0.0/8","ports":[443],
                                     "position":"header","base_url_envs":{}}]});
        let err = Catalog::from_json(&bad).unwrap_err().to_string();
        // Note: the raw schema error also embeds the entire failing JSON
        // instance verbatim, so it would trivially "contain" "mixed"/"host"/
        // "cidr" too -- that's not a meaningful assertion (it's the exact
        // trap a previous, vacuous version of this test fell into). Assert
        // on the actual sentence our message-building code produces, and
        // that the raw oneOf boilerplate is gone.
        assert_eq!(
            err,
            "catalog entry \"mixed\" mixes Host fields (host, port) with Range fields (cidr, ports); an entry must be either a Host entry (host+port) or a Range entry (cidr+ports), not both"
        );
        assert!(
            !err.contains("is not valid under any of the schemas"),
            "should replace the raw oneOf boilerplate; got: {err}"
        );
    }

    #[test]
    fn a_mixed_shape_entrys_positive_control_is_a_plain_host_entry() {
        // Same entry as above, minus the conflicting Range fields: a plain
        // Host entry, which must load cleanly.
        let good = json!({"entries":[{"id":"mixed","host":"example.com","port":443,
                                      "position":"header","base_url_envs":{}}]});
        let catalog = Catalog::from_json(&good).expect("host-only entry should parse");
        assert_eq!(catalog.entries[0].id, "mixed");
    }

    #[test]
    fn an_auth_required_entry_error_names_the_entry_id_and_that_key() {
        let bad = json!({"entries":[{"id":"anthropic","host":"api.anthropic.com","port":443,
                                     "position":"header","base_url_envs":{},
                                     "auth_required":false}]});
        let err = Catalog::from_json(&bad).unwrap_err().to_string();
        // Same caveat as above: assert the actual sentence, not a substring
        // that the raw schema error's embedded JSON would satisfy anyway.
        assert_eq!(
            err,
            "catalog entry \"anthropic\" sets unknown field \"auth_required\", which belongs to neither the Host nor the Range shape"
        );
        assert!(
            !err.contains("is not valid under any of the schemas"),
            "should replace the raw oneOf boilerplate; got: {err}"
        );
    }

    #[test]
    fn an_auth_required_entrys_positive_control_is_the_same_entry_without_it() {
        let good = json!({"entries":[{"id":"anthropic","host":"api.anthropic.com","port":443,
                                      "position":"header","base_url_envs":{}}]});
        let catalog = Catalog::from_json(&good).expect("entry without auth_required should parse");
        assert_eq!(catalog.entries[0].id, "anthropic");
    }

    #[test]
    fn an_other_kind_of_schema_failure_still_surfaces_via_the_fallback_message() {
        // Missing the required `position` field is neither a mixed-shape
        // entry nor an unknown key, so the legible-message path has nothing
        // to say and the raw schema error must still come through.
        let bad = json!({"entries":[{"id":"broken","host":"example.com","port":443,
                                     "base_url_envs":{}}]});
        let err = Catalog::from_json(&bad).unwrap_err().to_string();
        assert!(
            err.contains("failed schema validation"),
            "should fall back to the raw schema error; got: {err}"
        );
        assert!(
            !err.contains("mixes"),
            "should not claim a mixed shape; got: {err}"
        );
        assert!(
            !err.contains("unknown field"),
            "should not claim an unknown field; got: {err}"
        );
    }

    #[test]
    fn an_entry_with_no_id_does_not_panic_and_falls_back_to_the_raw_error() {
        let bad = json!({"entries":[{"host":"example.com","port":443,
                                     "cidr":"10.0.0.0/8","ports":[443],
                                     "position":"header","base_url_envs":{}}]});
        let err = Catalog::from_json(&bad).unwrap_err().to_string();
        assert!(
            err.contains("failed schema validation"),
            "should fall back to the raw schema error; got: {err}"
        );
    }

    #[test]
    fn an_entry_with_a_non_string_id_does_not_panic_and_falls_back_to_the_raw_error() {
        // Same shape of trap as the missing-`id` case above, but here `id`
        // is present and simply the wrong JSON type -- `.as_str()` must
        // return `None` rather than the code panicking on an unwrap.
        let bad = json!({"entries":[{"id":123,"host":"example.com","port":443,
                                     "cidr":"10.0.0.0/8","ports":[443],
                                     "position":"header","base_url_envs":{}}]});
        let err = Catalog::from_json(&bad).unwrap_err().to_string();
        assert!(
            err.contains("failed schema validation"),
            "should fall back to the raw schema error; got: {err}"
        );
    }

    /// Ruling 2: `HOST_ONLY_KEYS`, `RANGE_ONLY_KEYS` and
    /// `CATALOG_ENTRY_ALLOWED_KEYS` are a hand-duplicated summary of
    /// `catalog.schema.json`'s two `oneOf` branches, used only to build
    /// legible error prose -- the schema itself is the actual gate. This
    /// test parses the real schema file and asserts the two never drift:
    /// adding `Destination::cidr`/`ports` in this task is exactly the kind
    /// of change that could silently desync them.
    #[test]
    fn allowed_key_lists_match_the_schema_exactly() {
        use std::collections::BTreeSet;

        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../proto/schemas/catalog.schema.json"))
                .expect("catalog.schema.json must be valid JSON");

        let branches = schema
            .pointer("/properties/entries/items/oneOf")
            .and_then(|v| v.as_array())
            .expect("schema must have entries.items.oneOf as an array");
        assert_eq!(
            branches.len(),
            6,
            "expected exactly six oneOf branches (Host, Range, Tunnel, Verify, Public, Tcp); update this test if that changes"
        );

        let branch_keys = |branch: &serde_json::Value| -> BTreeSet<String> {
            branch
                .pointer("/properties")
                .and_then(|v| v.as_object())
                .expect("each oneOf branch must have a properties object")
                .keys()
                .cloned()
                .collect()
        };
        let branch_is_required = |branch: &serde_json::Value, key: &str| -> bool {
            branch
                .pointer("/required")
                .and_then(|v| v.as_array())
                .is_some_and(|req| req.iter().any(|k| k.as_str() == Some(key)))
        };

        let host_branch = branches
            .iter()
            .find(|b| branch_is_required(b, "host"))
            .expect("one oneOf branch must require 'host'");
        let range_branch = branches
            .iter()
            .find(|b| branch_is_required(b, "cidr"))
            .expect("one oneOf branch must require 'cidr'");

        let host_keys = branch_keys(host_branch);
        let range_keys = branch_keys(range_branch);

        // D3 (W2/W3): `websocket` is Host-exclusive in the schema (added only
        // to the Host oneOf branch), but it is not part of the Host-vs-Range
        // *shape* differentiation `HOST_ONLY_KEYS` encodes for
        // `legible_catalog_entry_error`'s mixed-shape detection (host+port vs
        // cidr+ports) -- excluded from this specific diff so the drift check
        // keeps pinning that pairing rather than every schema-level
        // difference between the two branches. It's still covered by the
        // union assertion below via `CATALOG_ENTRY_ALLOWED_KEYS`.
        let host_only: BTreeSet<String> = host_keys
            .difference(&range_keys)
            .filter(|k| k.as_str() != "websocket" && k.as_str() != "requests")
            .cloned()
            .collect();
        let range_only: BTreeSet<String> = range_keys.difference(&host_keys).cloned().collect();

        let expected_host_only: BTreeSet<String> =
            HOST_ONLY_KEYS.iter().map(|s| s.to_string()).collect();
        let expected_range_only: BTreeSet<String> =
            RANGE_ONLY_KEYS.iter().map(|s| s.to_string()).collect();

        assert_eq!(
            host_only, expected_host_only,
            "HOST_ONLY_KEYS has drifted from catalog.schema.json's Host-only branch properties"
        );
        assert_eq!(
            range_only, expected_range_only,
            "RANGE_ONLY_KEYS has drifted from catalog.schema.json's Range-only branch properties"
        );

        let tunnel_branch = branches
            .iter()
            .find(|b| branch_is_required(b, "tunnel_host"))
            .expect("one oneOf branch must require 'tunnel_host'");
        let tunnel_keys = branch_keys(tunnel_branch);
        let tunnel_only: BTreeSet<String> = tunnel_keys
            .difference(&host_keys.union(&range_keys).cloned().collect())
            .cloned()
            .collect();
        let expected_tunnel_only: BTreeSet<String> =
            TUNNEL_ONLY_KEYS.iter().map(|s| s.to_string()).collect();
        assert_eq!(
            tunnel_only, expected_tunnel_only,
            "TUNNEL_ONLY_KEYS has drifted from catalog.schema.json's Tunnel-only branch properties"
        );

        let verify_branch = branches
            .iter()
            .find(|b| branch_is_required(b, "algorithm"))
            .expect("one oneOf branch must require 'algorithm'");
        let verify_keys = branch_keys(verify_branch);

        let public_branch = branches
            .iter()
            .find(|b| branch_is_required(b, "public"))
            .expect("one oneOf branch must require 'public'");
        let public_keys = branch_keys(public_branch);
        let other_keys: BTreeSet<String> = host_keys
            .union(&range_keys)
            .chain(tunnel_keys.iter())
            .chain(verify_keys.iter())
            .cloned()
            .collect();
        let public_only: BTreeSet<String> = public_keys.difference(&other_keys).cloned().collect();
        let expected_public_only: BTreeSet<String> =
            PUBLIC_ONLY_KEYS.iter().map(|s| s.to_string()).collect();
        assert_eq!(
            public_only, expected_public_only,
            "PUBLIC_ONLY_KEYS has drifted from catalog.schema.json's Public-only branch properties"
        );

        let tcp_branch = branches
            .iter()
            .find(|b| branch_is_required(b, "tcp"))
            .expect("one oneOf branch must require 'tcp'");
        let tcp_keys = branch_keys(tcp_branch);
        let all_others: BTreeSet<String> = other_keys.union(&public_keys).cloned().collect();
        let tcp_only: BTreeSet<String> = tcp_keys.difference(&all_others).cloned().collect();
        let expected_tcp_only: BTreeSet<String> =
            TCP_ONLY_KEYS.iter().map(|s| s.to_string()).collect();
        assert_eq!(
            tcp_only, expected_tcp_only,
            "TCP_ONLY_KEYS has drifted from catalog.schema.json's Tcp-only branch properties"
        );

        let union: BTreeSet<String> = all_others.union(&tcp_keys).cloned().collect();
        let expected_union: BTreeSet<String> = CATALOG_ENTRY_ALLOWED_KEYS
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            union, expected_union,
            "CATALOG_ENTRY_ALLOWED_KEYS has drifted from the union of all six oneOf branches' properties"
        );
    }

    use std::net::Ipv4Addr;

    fn range_catalog_json(cidr: &str, ports: &[u16]) -> serde_json::Value {
        json!({
            "entries": [
                {
                    "id": "range-probe",
                    "cidr": cidr,
                    "ports": ports,
                    "position": "header",
                    "base_url_envs": {}
                }
            ]
        })
    }

    #[test]
    fn a_range_entry_parses_and_auth_required_is_true_even_with_no_credential_ref() {
        let catalog = Catalog::from_json(&range_catalog_json("192.168.49.0/24", &[18080])).unwrap();
        let entry = &catalog.entries[0];
        assert!(entry.credential_ref.is_none());
        assert!(
            entry.auth_required(),
            "a Range entry must require a token regardless of credential_ref (spec E4)"
        );
    }

    #[test]
    fn a_host_entry_with_no_credential_ref_does_not_require_auth() {
        // Positive control for the test above: auth_required() must not be
        // universally true, or the assertion above would be meaningless.
        let catalog = Catalog::from_json(&sample_catalog_json()).unwrap();
        let web = catalog.entries.iter().find(|e| e.id == "web").unwrap();
        assert!(!web.auth_required());
    }

    #[test]
    fn a_host_entry_with_a_credential_ref_requires_auth() {
        let catalog = Catalog::from_json(&sample_catalog_json()).unwrap();
        let anthropic = catalog
            .entries
            .iter()
            .find(|e| e.id == "anthropic")
            .unwrap();
        assert!(anthropic.auth_required());
    }

    #[test]
    fn resolve_range_destination_accepts_an_in_range_in_ports_address() {
        let catalog = Catalog::from_json(&range_catalog_json("192.168.49.0/24", &[18080])).unwrap();
        let entry = &catalog.entries[0];
        let (addr, port, rest) = entry
            .resolve_range_destination("/192.168.49.5:18080/get")
            .expect("in-range, in-ports destination must resolve");
        assert_eq!(addr, Ipv4Addr::new(192, 168, 49, 5));
        assert_eq!(port, 18080);
        assert_eq!(rest, "/get");
    }

    #[test]
    fn resolve_range_destination_rejects_an_address_outside_the_cidr() {
        let catalog = Catalog::from_json(&range_catalog_json("192.168.49.0/24", &[18080])).unwrap();
        let entry = &catalog.entries[0];
        let err = entry
            .resolve_range_destination("/10.96.0.1:18080/get")
            .expect_err("an out-of-range address must be refused");
        assert!(matches!(err, RangeError::AddressNotInRange));
    }

    #[test]
    fn resolve_range_destination_rejects_a_port_outside_the_allowed_list() {
        let catalog = Catalog::from_json(&range_catalog_json("192.168.49.0/24", &[18080])).unwrap();
        let entry = &catalog.entries[0];
        let err = entry
            .resolve_range_destination("/192.168.49.5:9999/get")
            .expect_err("a port not in the entry's ports list must be refused");
        assert!(matches!(err, RangeError::PortNotAllowed));
    }

    #[test]
    fn resolve_range_destination_rejects_an_ipv6_literal() {
        // Spec E7: IPv4 only, by construction -- Ipv4Addr::from_str simply
        // doesn't parse an IPv6 literal, so this needs no special-case code.
        let catalog = Catalog::from_json(&range_catalog_json("192.168.49.0/24", &[18080])).unwrap();
        let entry = &catalog.entries[0];
        let err = entry
            .resolve_range_destination("/[::1]:18080/get")
            .expect_err("an IPv6 literal must be refused");
        assert!(matches!(err, RangeError::Malformed));
    }

    #[test]
    fn resolve_range_destination_rejects_a_malformed_segment() {
        let catalog = Catalog::from_json(&range_catalog_json("192.168.49.0/24", &[18080])).unwrap();
        let entry = &catalog.entries[0];
        assert!(entry
            .resolve_range_destination("/not-an-address/get")
            .is_err());
        assert!(entry
            .resolve_range_destination("/192.168.49.5-no-port/get")
            .is_err());
    }

    fn ipv4net(s: &str) -> ipnet::Ipv4Net {
        s.parse().unwrap()
    }

    #[test]
    fn a_range_overlapping_loopback_is_refused() {
        let catalog = Catalog::from_json(&range_catalog_json("127.0.0.0/24", &[80])).unwrap();
        let err = catalog
            .validate_ranges(&[ipv4net("172.16.0.0/12")], None)
            .expect_err("loopback must never be approvable, no matter what's declared");
        assert!(err.to_string().contains("127.0.0.0/24"));
    }

    #[test]
    fn a_range_covering_the_cloud_metadata_address_is_refused() {
        let catalog = Catalog::from_json(&range_catalog_json("169.254.0.0/16", &[80])).unwrap();
        assert!(catalog
            .validate_ranges(&[ipv4net("172.16.0.0/12")], None)
            .is_err());
    }

    #[test]
    fn a_range_outside_every_denied_block_is_accepted() {
        // Positive control for the two tests above.
        let catalog = Catalog::from_json(&range_catalog_json("192.168.49.0/24", &[18080])).unwrap();
        assert!(catalog
            .validate_ranges(&[ipv4net("172.16.0.0/12")], None)
            .is_ok());
    }

    #[test]
    fn a_range_nested_inside_a_declared_internal_range_is_refused() {
        let catalog = Catalog::from_json(&range_catalog_json("10.96.0.0/16", &[80])).unwrap();
        let err = catalog
            .validate_ranges(&[ipv4net("10.96.0.0/12")], None)
            .expect_err("a range nested inside a declared internal range must be refused");
        assert!(err.to_string().contains("10.96.0.0/16"));
    }

    #[test]
    fn a_range_enclosing_a_declared_internal_range_is_refused() {
        // The spec's own example (E6): approving 10.0.0.0/8 must be refused
        // because it strictly ENCLOSES the declared 10.96.0.0/12 -- the
        // mirror image of the nested case above. Both directions must be
        // checked, or an operator could bypass the deny-list just by
        // approving something broader than what's declared.
        let catalog = Catalog::from_json(&range_catalog_json("10.0.0.0/8", &[80])).unwrap();
        assert!(catalog
            .validate_ranges(&[ipv4net("10.96.0.0/12")], None)
            .is_err());
    }

    #[test]
    fn the_api_server_address_is_always_denied() {
        let catalog = Catalog::from_json(&range_catalog_json("10.96.0.0/24", &[80])).unwrap();
        // internal_ranges deliberately doesn't cover 10.96.0.0/24 itself, so
        // this failure is isolated to the api_server check, not the general
        // declared-ranges check.
        let err = catalog
            .validate_ranges(
                &[ipv4net("192.0.2.0/24")],
                Some(Ipv4Addr::new(10, 96, 0, 1)),
            )
            .expect_err("the API server address must always be denied");
        assert!(err.to_string().contains("10.96.0.1"));
    }

    #[test]
    fn a_catalog_with_a_range_entry_and_no_declared_internal_ranges_fails_to_load() {
        let catalog = Catalog::from_json(&range_catalog_json("192.168.49.0/24", &[18080])).unwrap();
        let err = catalog
            .validate_ranges(&[], None)
            .expect_err("a Range entry with no declared internal ranges must fail closed");
        assert!(err.to_string().contains("KUBECLAW_INTERNAL_RANGES"));
    }

    #[test]
    fn the_same_catalog_with_declared_ranges_set_loads_fine() {
        // Positive control for the fail-closed test above -- same catalog,
        // only the presence of a declared range differs.
        let catalog = Catalog::from_json(&range_catalog_json("192.168.49.0/24", &[18080])).unwrap();
        assert!(catalog
            .validate_ranges(&[ipv4net("172.16.0.0/12")], None)
            .is_ok());
    }

    #[test]
    fn a_catalog_with_only_host_entries_validates_with_no_declared_ranges() {
        // The fail-closed requirement binds only to Range entries (spec
        // E6) -- a Host-only catalog must not be forced to declare
        // anything.
        let catalog = Catalog::from_json(&sample_catalog_json()).unwrap();
        assert!(catalog.validate_ranges(&[], None).is_ok());
    }

    #[test]
    fn has_range_entries_matches_a_catalog_with_a_range() {
        let catalog = Catalog::from_json(&range_catalog_json("192.168.49.0/24", &[18080])).unwrap();
        assert!(catalog.has_range_entries());
    }

    #[test]
    fn has_range_entries_is_false_for_a_host_only_catalog() {
        // Positive control for the test above.
        let catalog = Catalog::from_json(&sample_catalog_json()).unwrap();
        assert!(!catalog.has_range_entries());
    }

    #[test]
    fn from_json_rejects_an_entry_with_both_host_and_cidr() {
        let bad = json!({"entries":[{"id":"mixed","host":"example.com","port":443,
                                      "cidr":"10.0.0.0/8","ports":[443],
                                      "position":"header","base_url_envs":{}}]});
        assert!(Catalog::from_json(&bad).is_err());
    }

    // --- Ruling 1: the fail-closed serving property, pinned at runtime ---
    //
    // The compile-fail doctest on `Catalog` (above, in the main module)
    // proves `route` itself is unreachable from outside this module. These
    // two tests are the runtime half: they prove the *only* public route
    // (`ServableCatalog::route`) is unobtainable for a catalog whose Range
    // entries fail the deny-list, with a positive control proving the path
    // isn't just universally broken.

    #[test]
    fn into_servable_refuses_a_catalog_whose_range_overlaps_the_deny_list() {
        let catalog = Catalog::from_json(&range_catalog_json("127.0.0.0/24", &[80])).unwrap();
        let err = catalog
            .into_servable(&[ipv4net("172.16.0.0/12")], None)
            .expect_err("a Range overlapping the deny-list must never become servable");
        assert!(err.to_string().contains("127.0.0.0/24"));
    }

    #[test]
    fn into_servable_succeeds_and_routes_once_validation_passes() {
        // Positive control: into_servable is not just universally an error,
        // and once obtained, ServableCatalog::route behaves exactly like
        // the private Catalog::route it wraps.
        let catalog = Catalog::from_json(&range_catalog_json("192.168.49.0/24", &[18080])).unwrap();
        let servable = catalog
            .into_servable(&[ipv4net("172.16.0.0/12")], None)
            .expect("a range outside every denied block must become servable");
        let (entry, rest) = servable
            .route("/range-probe/192.168.49.5:18080/get")
            .expect("a servable catalog must still route");
        assert_eq!(entry.id, "range-probe");
        assert_eq!(rest, "/192.168.49.5:18080/get");
    }

    fn tunnel_catalog_json(host: &str, port: u16) -> serde_json::Value {
        json!({"entries": [{"id": "tunnel-echo", "tunnel_host": host, "tunnel_port": port}]})
    }

    #[test]
    fn a_tunnel_entry_parses_as_tunnel_never_as_host_or_range() {
        let catalog = Catalog::from_json(&tunnel_catalog_json("tcp-echo", 9000)).unwrap();
        let entry = &catalog.entries[0];
        match &entry.destination {
            Destination::Tunnel {
                tunnel_host,
                tunnel_port,
            } => {
                assert_eq!(tunnel_host, "tcp-echo");
                assert_eq!(*tunnel_port, 9000);
            }
            other => panic!("expected Destination::Tunnel, got {other:?}"),
        }
    }

    #[test]
    fn a_tunnel_entry_never_requires_auth_via_the_generic_path_but_the_connect_handler_requires_a_token(
    ) {
        // auth_required() is proxy_handler's own gate (Host/Range over ordinary
        // HTTP methods) and a Tunnel entry never reaches proxy_handler at all
        // (Task 3's parallel CONNECT handler intercepts it before routing) --
        // this pins that a Tunnel entry does not accidentally satisfy the
        // existing HTTP-path auth_required() check, which would be meaningless
        // for it either way.
        let catalog = Catalog::from_json(&tunnel_catalog_json("tcp-echo", 9000)).unwrap();
        assert!(!catalog.entries[0].auth_required());
    }

    #[test]
    fn a_mixed_tunnel_and_range_shaped_entry_is_rejected_by_from_json() {
        let bad = json!({"entries":[{"id":"mixed","tunnel_host":"x","tunnel_port":9000,
                                     "cidr":"10.0.0.0/8","ports":[9000]}]});
        assert!(Catalog::from_json(&bad).is_err());
    }

    fn verify_catalog_json(algorithm: &str) -> serde_json::Value {
        json!({
            "entries": [{
                "id": "slack-prod-signing-secret",
                "algorithm": algorithm,
                "credential_ref": { "kind": "Secret", "name": "broker-credentials", "key": "slack-signing-secret" }
            }]
        })
    }

    #[test]
    fn a_verify_entry_parses_as_verify_never_as_host_range_or_tunnel() {
        let catalog = Catalog::from_json(&verify_catalog_json("hmac_sha256")).unwrap();
        match &catalog.entries[0].destination {
            Destination::Verify { algorithm } => assert_eq!(algorithm, "hmac_sha256"),
            other => panic!("expected Destination::Verify, got {other:?}"),
        }
    }

    #[test]
    fn a_verify_entry_with_an_unrecognised_algorithm_fails_schema_validation() {
        assert!(Catalog::from_json(&verify_catalog_json("hmac_sha512")).is_err());
    }

    #[test]
    fn a_verify_entry_always_requires_auth_even_though_it_has_no_destination() {
        let catalog = Catalog::from_json(&verify_catalog_json("hmac_sha256")).unwrap();
        assert!(catalog.entries[0].auth_required());
    }

    #[test]
    fn a_verify_entry_missing_credential_ref_fails_schema_validation() {
        let bad = json!({"entries":[{"id":"x","algorithm":"hmac_sha256"}]});
        assert!(Catalog::from_json(&bad).is_err());
    }

    #[test]
    fn a_mixed_verify_and_host_shaped_entry_is_rejected_by_from_json() {
        let bad = json!({"entries":[{"id":"mixed","algorithm":"hmac_sha256",
                                      "host":"example.com","port":443,
                                      "credential_ref": {"kind":"Secret","name":"n","key":"k"}}]});
        assert!(Catalog::from_json(&bad).is_err());
    }

    #[test]
    fn ipv4_is_denied_matches_the_non_overridable_list() {
        let internal: Vec<ipnet::Ipv4Net> = vec!["10.244.0.0/16".parse().unwrap()];
        assert!(ipv4_is_denied(
            "127.0.0.1".parse().unwrap(),
            &internal,
            None
        ));
        assert!(ipv4_is_denied(
            "169.254.169.254".parse().unwrap(),
            &internal,
            None
        ));
        assert!(ipv4_is_denied(
            "10.244.5.5".parse().unwrap(),
            &internal,
            None
        ));
        assert!(!ipv4_is_denied("8.8.8.8".parse().unwrap(), &internal, None));
    }

    #[test]
    fn ipv4_is_denied_denies_the_api_server_address() {
        let api: std::net::Ipv4Addr = "10.96.0.1".parse().unwrap();
        assert!(ipv4_is_denied(api, &[], Some(api)));
        assert!(!ipv4_is_denied(
            "10.96.0.2".parse().unwrap(),
            &[],
            Some(api)
        ));
    }

    fn websocket_catalog_json(position: serde_json::Value) -> serde_json::Value {
        json!({
            "entries": [
                {
                    "id": "ws-upstream",
                    "host": "ws.upstream.test",
                    "port": 443,
                    "position": position,
                    "base_url_envs": {},
                    "websocket": true
                }
            ]
        })
    }

    #[test]
    fn a_websocket_entry_with_header_position_parses() {
        let catalog = Catalog::from_json(&websocket_catalog_json(json!("header"))).unwrap();
        assert!(catalog.entries[0].websocket);
    }

    #[test]
    fn a_websocket_entry_with_body_position_is_rejected() {
        let bad = websocket_catalog_json(json!({"type": "body", "field": "client_secret"}));
        let err = Catalog::from_json(&bad).unwrap_err().to_string();
        assert!(err.contains("ws-upstream"));
        assert!(err.contains("websocket: true"));
    }

    #[test]
    fn a_websocket_entry_with_basic_position_is_rejected() {
        let bad = websocket_catalog_json(json!({"type": "basic", "username_field": "client_id"}));
        assert!(Catalog::from_json(&bad).is_err());
    }

    #[test]
    fn a_websocket_field_on_a_range_entry_fails_schema_validation() {
        let bad = json!({"entries":[{"id":"r","cidr":"192.168.49.0/24","ports":[443],
                                      "position":"header","base_url_envs":{},"websocket":true}]});
        let err = Catalog::from_json(&bad).unwrap_err().to_string();
        assert!(
            err.contains("failed schema validation"),
            "a Range entry naming `websocket` has no allowed-keys branch to match; got: {err}"
        );
    }

    #[test]
    fn a_websocket_field_on_a_tunnel_entry_fails_schema_validation() {
        let bad =
            json!({"entries":[{"id":"t","tunnel_host":"x","tunnel_port":9000,"websocket":true}]});
        assert!(Catalog::from_json(&bad).is_err());
    }

    #[test]
    fn an_entry_omitting_websocket_defaults_to_false() {
        // Positive control / backward-compat: every catalog written before
        // this field existed must keep parsing with websocket == false.
        let catalog = Catalog::from_json(&sample_catalog_json()).unwrap();
        assert!(!catalog.entries[0].websocket);
    }

    #[test]
    fn a_k8s_credential_ref_parses_with_name_and_key() {
        let v = json!({"entries":[{"id":"x","host":"h.example.com","port":443,"position":"header",
            "base_url_envs":{}, "credential_ref":{"kind":"k8s","name":"ext","key":"tok"}}]});
        let c = Catalog::from_json(&v).unwrap();
        let r = c.entries[0].credential_ref.as_ref().unwrap();
        assert_eq!(
            (r.kind.as_str(), r.name.as_str(), r.key.as_str()),
            ("k8s", "ext", "tok")
        );
    }

    /// Spec 4.5: the JSON form of a vault ref is {kind, path, field}; in memory `name` carries the path and `key` the
    /// field (SecretRef keeps its three fields).
    #[test]
    fn a_vault_credential_ref_maps_path_and_field_onto_name_and_key_and_back() {
        let v = json!({"entries":[{"id":"x","host":"h.example.com","port":443,"position":"header",
            "base_url_envs":{}, "credential_ref":{"kind":"vault","path":"kv/team/slack","field":"signing"}}]});
        let c = Catalog::from_json(&v).unwrap();
        let r = c.entries[0].credential_ref.clone().unwrap();
        assert_eq!(
            (r.kind.as_str(), r.name.as_str(), r.key.as_str()),
            ("vault", "kv/team/slack", "signing")
        );
        let wire = serde_json::to_value(&r).unwrap();
        assert_eq!(
            wire,
            json!({"kind":"vault","path":"kv/team/slack","field":"signing"})
        );
        // A non-vault ref serialises exactly as before (name/key, no path/field keys).
        let plain = SecretRef {
            kind: "Secret".into(),
            name: "n".into(),
            key: "k".into(),
        };
        assert_eq!(
            serde_json::to_value(&plain).unwrap(),
            json!({"kind":"Secret","name":"n","key":"k"})
        );
    }

    #[test]
    fn secret_ref_deserialisation_is_fail_closed_on_unknown_kinds_and_wrong_fields() {
        for bad in [
            json!({"kind":"aws","name":"n","key":"k"}),
            json!({"kind":"vault","name":"n","key":"k"}),
            json!({"kind":"k8s","path":"p","field":"f"}),
            json!({"kind":"Secret","name":"","key":"k"}),
            json!({"kind":"vault","path":"kv/a","field":"f","extra":1}),
        ] {
            assert!(
                serde_json::from_value::<SecretRef>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    // ---- public egress (docs/specs/2026-10-24-v2-public-egress.md) -------------------------------------------

    fn public_catalog_json(public: serde_json::Value) -> serde_json::Value {
        json!({"entries": [{"id": "web-public", "public": public}]})
    }

    fn public_policy_entry(hosts: &[&str], any_public: bool, ports: &[u16]) -> CatalogEntry {
        CatalogEntry {
            requests: None,
            websocket: false,
            id: "web-public".to_string(),
            destination: Destination::Public {
                public: PublicPolicy {
                    hosts: hosts.iter().map(|h| h.to_string()).collect(),
                    any_public,
                    ports: ports.to_vec(),
                    allow_private_cidrs: vec![],
                },
            },
            scheme: Default::default(),
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: None,
        }
    }

    /// H7: `public_admits` is the one host/port rule; path mode (`resolve_public_destination`) and CONNECT share it.
    #[test]
    fn public_admits_is_the_one_definition_path_mode_uses() {
        let globs = public_policy_entry(&["api.acme.test", "*.pub.acme.test"], false, &[8443]);
        let any = public_policy_entry(&[], true, &[443, 8443]);
        for (e, host, port, want) in [
            (&globs, "api.acme.test", 8443u16, Ok(())),
            (&globs, "x.pub.acme.test", 8443, Ok(())),
            (
                &globs,
                "pub.acme.test",
                8443,
                Err(PublicError::HostNotAllowed),
            ),
            (
                &globs,
                "other.acme.test",
                8443,
                Err(PublicError::HostNotAllowed),
            ),
            (
                &globs,
                "api.acme.test",
                443,
                Err(PublicError::PortNotAllowed),
            ),
            (&any, "anything.example.net", 443, Ok(())),
            (
                &any,
                "anything.example.net",
                9999,
                Err(PublicError::PortNotAllowed),
            ),
        ] {
            assert_eq!(e.public_admits(host, port), want, "{host}:{port}");
            // Path mode agrees with CONNECT for every well-formed case.
            let via_path = e
                .resolve_public_destination(&format!("/{host}:{port}/x"))
                .map(|_| ());
            assert_eq!(via_path, want, "path mode {host}:{port}");
        }
    }

    #[test]
    fn public_arm_parses_hosts_and_defaults_ports_to_443() {
        let c = Catalog::from_json(&public_catalog_json(
            json!({"hosts": ["*.example.org", "exact.name"]}),
        ))
        .unwrap();
        let Destination::Public { public } = &c.entries[0].destination else {
            panic!("not a Public entry")
        };
        assert_eq!(
            public.hosts,
            vec!["*.example.org".to_string(), "exact.name".to_string()]
        );
        assert!(!public.any_public);
        assert_eq!(public.ports, vec![443], "ports defaults to [443]");
        assert!(public.allow_private_cidrs.is_empty());
        // Control: an existing Host entry still parses as Host (Public is last in the untagged enum).
        let h = Catalog::from_json(&sample_catalog_json()).unwrap();
        assert!(matches!(h.entries[0].destination, Destination::Host { .. }));
    }

    #[test]
    fn public_arm_parses_any_public_ports_and_allow_private_cidrs() {
        let c = Catalog::from_json(&public_catalog_json(
            json!({"any_public": true, "ports": [443, 8443], "allow_private_cidrs": ["192.168.58.13/32"]}),
        ))
        .unwrap();
        let Destination::Public { public } = &c.entries[0].destination else {
            panic!("not a Public entry")
        };
        assert!(public.any_public && public.hosts.is_empty());
        assert_eq!(public.ports, vec![443, 8443]);
        assert_eq!(
            public.allow_private_cidrs,
            vec![ipv4net("192.168.58.13/32")]
        );
        // The arm round-trips through serde (the coordinator reads the same file).
        let back: Catalog = serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn public_neither_hosts_nor_any_public_is_rejected() {
        for public in [
            json!({}),
            json!({"hosts": []}),
            json!({"any_public": false}),
            json!({"ports": [443]}),
        ] {
            let err = Catalog::from_json(&public_catalog_json(public.clone()))
                .unwrap_err()
                .to_string();
            assert_eq!(
                err,
                "entry 'web-public': public entry must set a non-empty hosts or any_public: true",
                "{public}"
            );
        }
    }

    #[test]
    fn public_both_is_rejected_and_each_alone_is_the_control() {
        let err = Catalog::from_json(&public_catalog_json(
            json!({"hosts": ["example.org"], "any_public": true}),
        ))
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "entry 'web-public': public entry sets both hosts and any_public: true; choose one"
        );
        assert!(
            Catalog::from_json(&public_catalog_json(json!({"hosts": ["example.org"]}))).is_ok()
        );
        assert!(Catalog::from_json(&public_catalog_json(json!({"any_public": true}))).is_ok());
    }

    #[test]
    fn public_star_in_hosts_is_rejected_before_validate_pattern_sees_it() {
        // `service_policy::validate_pattern("*")` is Ok, so this message can only come from the earlier explicit check.
        for hosts in [
            json!(["*"]),
            json!(["*", "*.example.org"]),
            json!(["*.example.org", "*"]),
        ] {
            let err = Catalog::from_json(&public_catalog_json(json!({ "hosts": hosts })))
                .unwrap_err()
                .to_string();
            assert_eq!(err, "entry 'web-public': host pattern '*' is not allowed in hosts; use any_public: true", "{hosts}");
        }
    }

    #[test]
    fn public_uppercase_or_ip_or_port_or_scheme_pattern_is_rejected() {
        for bad in [
            "Example.org",
            "1.2.3.4",
            "example.org:443",
            "https://example.org",
            "a.*.org",
            "*example.org",
            "example.org/x",
        ] {
            let err = Catalog::from_json(&public_catalog_json(json!({ "hosts": [bad] })))
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with("entry 'web-public': host pattern '"),
                "{bad}: {err}"
            );
        }
        assert!(Catalog::from_json(&public_catalog_json(
            json!({"hosts": ["*.example.org", "a.example.net"]})
        ))
        .is_ok());
    }

    #[test]
    fn public_zero_or_empty_ports_are_rejected_for_a_hand_built_catalog() {
        // The schema already refuses these in JSON; a Rust-built Catalog reaches validate_public_entries directly.
        let zero = Catalog {
            entries: vec![public_policy_entry(&["example.org"], false, &[443, 0])],
        };
        assert_eq!(
            zero.validate_public_entries().unwrap_err().to_string(),
            "entry 'web-public': public ports must be in 1..=65535"
        );
        let empty = Catalog {
            entries: vec![public_policy_entry(&["example.org"], false, &[])],
        };
        assert_eq!(
            empty.validate_public_entries().unwrap_err().to_string(),
            "entry 'web-public': public ports must not be empty"
        );
        let ok = Catalog {
            entries: vec![public_policy_entry(&["example.org"], false, &[443])],
        };
        assert!(ok.validate_public_entries().is_ok());
    }

    #[test]
    fn public_with_credential_ref_is_rejected_legibly() {
        let bad = json!({"entries": [{"id": "web-public", "public": {"hosts": ["example.org"]},
                                      "credential_ref": {"kind": "Secret", "name": "s", "key": "k"}}]});
        let err = Catalog::from_json(&bad).unwrap_err().to_string();
        assert_eq!(err, "entry 'web-public': a public entry carries no credential_ref (nothing is stamped toward a public host)");
    }

    #[test]
    fn public_with_scheme_position_or_websocket_is_rejected_and_base_url_envs_is_the_control() {
        for (key, value) in [
            ("scheme", json!("https")),
            ("position", json!("header")),
            ("websocket", json!(true)),
        ] {
            let bad = json!({"entries": [{"id": "web-public", "public": {"hosts": ["example.org"]}, key: value}]});
            assert!(Catalog::from_json(&bad).is_err(), "{key}");
        }
        let ok = json!({"entries": [{"id": "web-public", "public": {"hosts": ["example.org"]}, "base_url_envs": {}}]});
        assert!(Catalog::from_json(&ok).is_ok());
    }

    #[test]
    fn public_mixed_with_host_or_range_fields_names_the_id_and_the_fields() {
        let bad = json!({"entries": [{"id": "mixed-pub", "public": {"hosts": ["example.org"]},
                                      "host": "example.com", "port": 443, "position": "header", "base_url_envs": {}}]});
        let err = Catalog::from_json(&bad).unwrap_err().to_string();
        assert_eq!(
            err,
            "catalog entry \"mixed-pub\" mixes the public field with other destination fields (host, port); a public entry carries only id, public and base_url_envs"
        );
        assert!(
            !err.contains("is not valid under any of the schemas"),
            "{err}"
        );
    }

    #[test]
    fn public_auth_required_is_true() {
        // Mutation that must make this fail: drop `Destination::Public` from `auth_required`.
        let e = public_policy_entry(&["example.org"], false, &[443]);
        assert!(e.credential_ref.is_none());
        assert!(
            e.auth_required(),
            "a public entry with no credential_ref is still never an open route"
        );
        // Control: a Host passthrough with no credential_ref does not require auth.
        let h = Catalog::from_json(&sample_catalog_json()).unwrap();
        assert!(!h.entries[1].auth_required());
    }

    #[test]
    fn resolve_public_destination_table() {
        let e = public_policy_entry(&["example.org", "*.example.org"], false, &[443, 8443]);
        let r = |rest: &str| e.resolve_public_destination(rest);
        let ok = |h: &str, p: u16, path: &str| Ok((h.to_string(), p, path.to_string()));
        assert_eq!(r("/example.org/x"), ok("example.org", 443, "/x"));
        assert_eq!(r("/example.org:8443/x/y"), ok("example.org", 8443, "/x/y"));
        assert_eq!(
            r("/example.org"),
            ok("example.org", 443, "/"),
            "no trailing path -> /"
        );
        assert_eq!(r("/example.org/"), ok("example.org", 443, "/"));
        assert_eq!(
            r("/a.b.example.org:443/p"),
            ok("a.b.example.org", 443, "/p")
        );
        for malformed in [
            "/1.2.3.4/x",
            "/127.1/",
            "/0x7f.1/",
            "/[::1]:443/",
            "/Example.org/",
            "/example.org./",
            "/a@b.org/",
            "/exa%6dple.org/",
            "/example.org:+443/",
            "/example.org:0/",
            "/example.org:99999/",
            "/example.org:/",
            "/example.org:443:80/",
            "//x",
            "/",
            "",
            "example.org/x",
            "/example.org\\x",
            "/example.org/x\\y",
            "/localhost/",
        ] {
            assert_eq!(r(malformed), Err(PublicError::Malformed), "{malformed:?}");
        }
        assert_eq!(r("/evil.net/"), Err(PublicError::HostNotAllowed));
        assert_eq!(r("/example.org:80/"), Err(PublicError::PortNotAllowed));
        // Order: shape, then host, then port -- a wrong host never leaks whether the port was fine.
        assert_eq!(r("/evil.net:80/"), Err(PublicError::HostNotAllowed));
        // A default 443 that is not listed is a port refusal, there is no "first of ports" rule (F10).
        let only_8443 = public_policy_entry(&["example.org"], false, &[8443]);
        assert_eq!(
            only_8443.resolve_public_destination("/example.org/"),
            Err(PublicError::PortNotAllowed)
        );
        assert_eq!(
            only_8443.resolve_public_destination("/example.org:8443/"),
            ok("example.org", 8443, "/")
        );
    }

    #[test]
    fn public_glob_admission_goes_through_the_entry() {
        let e = public_policy_entry(&["*.example.org", "exact.name"], false, &[443]);
        for host in ["a.example.org", "a.b.example.org", "exact.name"] {
            assert!(
                e.resolve_public_destination(&format!("/{host}/")).is_ok(),
                "{host}"
            );
        }
        for host in ["example.org", "badexample.org", "other.name"] {
            assert_eq!(
                e.resolve_public_destination(&format!("/{host}/")),
                Err(PublicError::HostNotAllowed),
                "{host}"
            );
        }
        let any = public_policy_entry(&[], true, &[443]);
        assert!(any
            .resolve_public_destination("/anything.example.net/x")
            .is_ok());
        assert_eq!(
            any.resolve_public_destination("/127.0.0.1/x"),
            Err(PublicError::Malformed),
            "any_public still refuses IP literals"
        );
    }

    #[test]
    #[should_panic(expected = "resolve_public_destination called on non-Public entry")]
    fn resolve_public_destination_panics_on_a_host_entry() {
        let h = Catalog::from_json(&sample_catalog_json()).unwrap();
        let _ = h.entries[0].resolve_public_destination("/example.org/");
    }

    #[test]
    fn has_public_entries_and_needs_internal_ranges() {
        let public =
            Catalog::from_json(&public_catalog_json(json!({"hosts": ["example.org"]}))).unwrap();
        assert!(
            public.has_public_entries()
                && !public.has_range_entries()
                && public.needs_internal_ranges()
        );
        let range = Catalog::from_json(&range_catalog_json("192.168.49.0/24", &[18080])).unwrap();
        assert!(!range.has_public_entries() && range.needs_internal_ranges());
        let host_only = Catalog::from_json(&sample_catalog_json()).unwrap();
        assert!(!host_only.has_public_entries() && !host_only.needs_internal_ranges());
    }

    fn tcp_catalog_json(tcp: serde_json::Value) -> serde_json::Value {
        json!({"entries": [{"id": "db-tcp", "tcp": tcp}]})
    }

    fn tcp_entry(hosts: &[&str], cidrs: &[&str], ports: &[u16]) -> CatalogEntry {
        CatalogEntry {
            requests: None,
            websocket: false,
            id: "db-tcp".to_string(),
            destination: Destination::Tcp {
                tcp: TcpPolicy {
                    hosts: hosts.iter().map(|h| h.to_string()).collect(),
                    cidrs: cidrs.iter().map(|c| c.parse().unwrap()).collect(),
                    ports: ports.to_vec(),
                },
            },
            scheme: Default::default(),
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: None,
        }
    }

    #[test]
    fn tcp_entries_parse_into_the_tcp_arm_and_ports_are_required() {
        let c = Catalog::from_json(&tcp_catalog_json(
            json!({"hosts":["db.corp.test","*.svc.corp.test"],"cidrs":["198.51.100.0/24"],"ports":[5432]}),
        ))
        .unwrap();
        let Destination::Tcp { tcp } = &c.entries[0].destination else {
            panic!("not a Tcp entry")
        };
        assert_eq!(tcp.hosts, ["db.corp.test", "*.svc.corp.test"]);
        assert_eq!(tcp.cidrs, vec![ipv4net("198.51.100.0/24")]);
        assert_eq!(tcp.ports, [5432]);
        for ok in [
            json!({"hosts":["db.corp.test"],"ports":[22]}),
            json!({"cidrs":["198.51.100.7/32"],"ports":[22]}),
        ] {
            assert!(
                Catalog::from_json(&tcp_catalog_json(ok.clone())).is_ok(),
                "{ok}"
            );
        }
        // T2: no port default; the schema refuses a missing `ports`.
        assert!(Catalog::from_json(&tcp_catalog_json(json!({"hosts":["db.corp.test"]}))).is_err());
        // Control: a public entry still parses as Public (Tcp is last in the untagged enum).
        let p = Catalog::from_json(&public_catalog_json(json!({"hosts":["example.org"]}))).unwrap();
        assert!(matches!(
            p.entries[0].destination,
            Destination::Public { .. }
        ));
    }

    #[test]
    fn a_tcp_cidr_prefix_over_32_is_refused() {
        // The schema pattern bounds the prefix length to 0-32 and refuses this first.
        assert!(Catalog::from_json(&tcp_catalog_json(
            json!({"cidrs":["10.0.0.0/33"],"ports":[22]})
        ))
        .is_err());
        assert!(
            Catalog::from_json(&tcp_catalog_json(
                json!({"cidrs":["10.0.0.0/32"],"ports":[22]})
            ))
            .is_ok(),
            "control: /32 loads"
        );
    }

    #[test]
    fn tcp_rust_validation_checks_what_the_schema_cannot() {
        let err = |e: CatalogEntry| {
            Catalog { entries: vec![e] }
                .validate_tcp_entries()
                .unwrap_err()
                .to_string()
        };
        assert!(err(tcp_entry(&[], &[], &[22]))
            .contains("entry 'db-tcp': tcp entry must set a non-empty hosts or cidrs"));
        assert!(err(tcp_entry(&["*"], &[], &[22])).contains("host pattern '*' is not allowed"));
        let bad = err(tcp_entry(&["Bad_Host"], &[], &[22]));
        assert!(
            bad.contains("entry 'db-tcp'") && bad.contains("lower-case DNS name"),
            "{bad}"
        );
        assert!(err(tcp_entry(&["db.corp.test"], &[], &[])).contains("tcp ports must not be empty"));
        assert!(err(tcp_entry(&["db.corp.test"], &[], &[0])).contains("1..=65535"));
        // Control: a well-formed entry passes.
        let ok = Catalog {
            entries: vec![tcp_entry(&["db.corp.test"], &["198.51.100.0/24"], &[22])],
        };
        assert!(ok.validate_tcp_entries().is_ok());
        // from_json runs it: an entry with neither hosts nor cidrs never loads.
        assert!(Catalog::from_json(&tcp_catalog_json(json!({"ports":[22]}))).is_err());
    }

    #[test]
    fn a_tcp_entry_mixed_with_another_arm_gets_a_legible_error() {
        let mixed = |key: &str, value: serde_json::Value| {
            let mut e = json!({"id":"db-tcp","tcp":{"hosts":["db.corp.test"],"ports":[22]}});
            e[key] = value;
            Catalog::from_json(&json!({"entries":[e]}))
                .unwrap_err()
                .to_string()
        };
        let m = mixed(
            "credential_ref",
            json!({"kind":"Secret","name":"s","key":"k"}),
        );
        assert!(m.contains("a tcp entry carries no credential_ref"), "{m}");
        for (k, v) in [
            ("host", json!("h")),
            ("public", json!({"hosts":["example.org"]})),
            ("tunnel_host", json!("t")),
            ("base_url_envs", json!({})),
        ] {
            let m = mixed(k, v);
            assert!(
                m.contains("mixes the tcp field") && m.contains(k) && m.contains("db-tcp"),
                "{k}: {m}"
            );
        }
    }

    /// T3, spec 7: the admission table. Host is checked before port; non-strict numeric spellings are neither literals nor names.
    #[test]
    fn tcp_admits_table() {
        let e = tcp_entry(
            &["db.corp.test", "*.svc.corp.test"],
            &["198.51.100.0/24", "203.0.113.7/32"],
            &[5432, 22],
        );
        let (host_no, port_no) = (Err(TcpError::HostNotAllowed), Err(TcpError::PortNotAllowed));
        for (host, port, want) in [
            ("db.corp.test", 5432, Ok(())),
            ("a.svc.corp.test", 22, Ok(())),
            ("198.51.100.9", 5432, Ok(())),
            ("203.0.113.7", 22, Ok(())),
            ("203.0.113.8", 22, host_no), // outside every cidr
            ("198.51.101.9", 22, host_no),
            ("db.corp.test", 80, port_no),
            ("198.51.100.9", 80, port_no),
            ("other.test", 80, host_no),    // host is checked before port
            ("svc.corp.test", 22, host_no), // a glob never admits its bare apex
            ("other.test", 22, host_no),
            // Not strict literals, and not names either (the last label is numeric / a single label / empty):
            ("198.51.100", 22, host_no),
            ("0xc6.51.100.9", 22, host_no),
            ("0306.51.100.9", 22, host_no),
            ("3325256713", 22, host_no), // 198.51.100.9 as a single decimal
            ("198.51.100.9.", 22, host_no), // pre-normalisation form only: the handler strips one dot first (Task 4 pins the wire behaviour)
            ("198.51.100.09", 22, host_no), // leading zero
            ("::1", 22, host_no),
            ("[::1]", 22, host_no),
            ("", 22, host_no),
        ] {
            assert_eq!(e.tcp_admits(host, port), want, "{host}:{port}");
        }
        // A cidr-only entry admits no name; a hosts-only entry admits no literal.
        assert_eq!(
            tcp_entry(&[], &["198.51.100.0/24"], &[22]).tcp_admits("db.corp.test", 22),
            host_no
        );
        assert_eq!(
            tcp_entry(&["db.corp.test"], &[], &[22]).tcp_admits("198.51.100.9", 22),
            host_no
        );
    }

    #[test]
    #[should_panic(expected = "tcp_admits called on non-Tcp entry")]
    fn tcp_admits_panics_on_a_non_tcp_entry() {
        let _ = public_policy_entry(&["example.org"], false, &[443]).tcp_admits("example.org", 443);
    }

    /// T5: bidirectional overlap with the deny-list is refused (including the API server and "this network"); public cidrs
    /// are fine; the internal ranges are still required.
    #[test]
    fn tcp_cidrs_that_overlap_the_deny_list_either_way_are_refused_and_public_cidrs_are_allowed() {
        let internal = [ipv4net("10.96.0.0/12")];
        let api = Some("10.96.0.1".parse().unwrap());
        let load = |cidr: &str| {
            Catalog {
                entries: vec![tcp_entry(&[], &[cidr], &[22])],
            }
            .validate_ranges(&internal, api)
        };
        for denied in [
            "127.0.0.0/8",
            "127.0.0.1/32",
            "169.254.169.254/32",
            "169.254.0.0/16",
            "0.0.0.0/0",
            "0.0.0.0/8",
            "0.5.0.0/16",
            "224.0.0.0/4",
            "255.255.255.255/32",
            "10.96.0.0/12",
            "10.96.5.0/24",
            "10.0.0.0/8",
            "10.96.0.1/32",
        ] {
            let e = load(denied).unwrap_err().to_string();
            assert!(
                e.contains("entry 'db-tcp'") && e.contains("overlaps"),
                "{denied}: {e}"
            );
        }
        for ok in [
            "192.168.58.10/32",
            "198.51.100.0/24",
            "8.8.8.0/24",
            "172.16.5.0/24",
            "10.1.0.0/16",
        ] {
            assert!(load(ok).is_ok(), "{ok}");
        }
        let none = Catalog {
            entries: vec![tcp_entry(&[], &["198.51.100.0/24"], &[22])],
        }
        .validate_ranges(&[], None)
        .unwrap_err()
        .to_string();
        assert!(none.contains("KUBECLAW_INTERNAL_RANGES"), "{none}");
        assert!(Catalog {
            entries: vec![tcp_entry(&[], &["127.0.0.1/32"], &[22])]
        }
        .into_servable(&internal, api)
        .is_err());
    }

    /// Review Focus 1 (T6): CONNECT matches Tunnel entries first, so a tcp entry admitting a Tunnel entry's exact authority
    /// is refused at load -- by pattern and by literal -- with a positive control that differs in one property.
    #[test]
    fn tcp_entry_admitting_a_tunnel_authority_is_refused_by_pattern_and_by_literal() {
        let load = |tunnel_host: &str, tunnel_port: u16, tcp: serde_json::Value| {
            Catalog::from_json(&json!({"entries":[
                {"id":"tun","tunnel_host":tunnel_host,"tunnel_port":tunnel_port},
                {"id":"db-tcp","tcp":tcp}
            ]}))
        };
        // By literal: the tunnel host is an IPv4 literal inside cidrs, the port is listed.
        let e = load(
            "192.168.58.11",
            9000,
            json!({"cidrs":["192.168.58.0/24"],"ports":[9000]}),
        )
        .unwrap_err()
        .to_string();
        assert!(
            e.contains("entry 'db-tcp'") && e.contains("tun") && e.contains("192.168.58.11:9000"),
            "{e}"
        );
        assert!(
            load(
                "192.168.58.11",
                9000,
                json!({"cidrs":["192.168.58.0/24"],"ports":[9001]})
            )
            .is_ok(),
            "other port"
        );
        assert!(
            load(
                "192.168.58.11",
                9000,
                json!({"cidrs":["192.168.59.0/24"],"ports":[9000]})
            )
            .is_ok(),
            "other cidr"
        );
        // By pattern: the tunnel host is a name matching hosts.
        let e = load(
            "api.acme.test",
            6000,
            json!({"hosts":["*.acme.test"],"ports":[6000]}),
        )
        .unwrap_err()
        .to_string();
        assert!(
            e.contains("entry 'db-tcp'") && e.contains("api.acme.test:6000"),
            "{e}"
        );
        assert!(
            load(
                "api.acme.test",
                6000,
                json!({"hosts":["*.acme.test"],"ports":[6001]})
            )
            .is_ok(),
            "other port"
        );
        assert!(
            load(
                "api.acme.test",
                6000,
                json!({"hosts":["*.other.test"],"ports":[6000]})
            )
            .is_ok(),
            "other pattern"
        );
        // The tunnel host is normalised as find_tunnel_entry does (case, one trailing dot).
        assert!(load(
            "API.Acme.Test.",
            6000,
            json!({"hosts":["api.acme.test"],"ports":[6000]})
        )
        .is_err());
    }

    #[test]
    fn needs_internal_ranges_counts_tcp_entries() {
        let tcp = Catalog::from_json(&tcp_catalog_json(
            json!({"hosts":["db.corp.test"],"ports":[22]}),
        ))
        .unwrap();
        assert!(tcp.has_tcp_entries() && tcp.needs_internal_ranges());
        assert!(!tcp.has_range_entries() && !tcp.has_public_entries());
        let host_only = Catalog::from_json(&json!({"entries":[
            {"id":"echo","host":"echo","port":8080,"scheme":"http","position":"header","base_url_envs":{}}
        ]}))
        .unwrap();
        assert!(!host_only.has_tcp_entries() && !host_only.needs_internal_ranges());
    }

    /// Review Focus 1 (T1): a tcp entry is CONNECT-only. `route` answers `None` for its id exactly as for an unknown id.
    #[test]
    fn route_never_returns_a_tcp_entry() {
        let c = Catalog::from_json(&json!({"entries":[
            {"id":"db-tcp","tcp":{"hosts":["db.corp.test"],"ports":[22]}},
            {"id":"echo","host":"echo","port":8080,"scheme":"http","position":"header","base_url_envs":{}}
        ]}))
        .unwrap();
        assert!(
            c.route("/db-tcp/x").is_none()
                && c.route("/db-tcp").is_none()
                && c.route("db-tcp/x").is_none()
        );
        assert!(
            c.route("/echo/x").is_some(),
            "control: a Host entry still routes"
        );
        assert!(
            c.entries[0].auth_required(),
            "fail closed if route ever changed"
        );
    }

    #[test]
    fn public_without_internal_ranges_fails_validate_ranges_and_ranges_are_the_control() {
        let catalog = Catalog {
            entries: vec![public_policy_entry(&["example.org"], false, &[443])],
        };
        let err = catalog
            .validate_ranges(&[], None)
            .expect_err("a public entry with no declared ranges must fail closed");
        let text = err.to_string();
        assert!(
            text.contains("Range, public or tcp entry")
                && text.contains("KUBECLAW_INTERNAL_RANGES"),
            "{text}"
        );
        assert!(
            catalog
                .validate_ranges(&[ipv4net("10.96.0.0/12")], None)
                .is_ok(),
            "control: the same catalog loads with ranges"
        );
    }

    #[test]
    fn public_allow_private_cidrs_overlapping_an_internal_range_is_rejected() {
        let mut e = public_policy_entry(&["example.org"], false, &[443]);
        let Destination::Public { public } = &mut e.destination else {
            unreachable!()
        };
        public.allow_private_cidrs = vec![ipv4net("10.96.0.0/16")];
        let catalog = Catalog { entries: vec![e] };
        let err = catalog
            .validate_ranges(&[ipv4net("10.96.0.0/12")], None)
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("entry 'web-public': ") && err.contains("overlaps"),
            "{err}"
        );
    }

    #[test]
    fn public_allow_private_cidrs_outside_private_space_is_rejected_and_a_private_one_is_the_control(
    ) {
        let with = |cidr: &str| {
            let mut e = public_policy_entry(&["example.org"], false, &[443]);
            let Destination::Public { public } = &mut e.destination else {
                unreachable!()
            };
            public.allow_private_cidrs = vec![ipv4net(cidr)];
            Catalog { entries: vec![e] }
        };
        let internal = [ipv4net("10.96.0.0/12")];
        let err = with("8.8.8.0/24")
            .validate_ranges(&internal, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not inside private/shared space"), "{err}");
        for denied in ["127.0.0.0/8", "169.254.0.0/16"] {
            assert!(
                with(denied).validate_ranges(&internal, None).is_err(),
                "{denied} can never be opened"
            );
        }
        assert!(with("192.168.58.13/32")
            .validate_ranges(&internal, None)
            .is_ok());
    }

    #[test]
    fn into_servable_refuses_a_public_catalog_without_ranges() {
        let catalog = Catalog {
            entries: vec![public_policy_entry(&["example.org"], false, &[443])],
        };
        assert!(catalog.clone().into_servable(&[], None).is_err());
        let servable = catalog
            .into_servable(&[ipv4net("10.96.0.0/12")], None)
            .unwrap();
        let (entry, rest) = servable.route("/web-public/example.org/x").unwrap();
        assert_eq!(
            (entry.id.as_str(), rest.as_str()),
            ("web-public", "/example.org/x")
        );
    }

    // ---- request rules (docs/specs/2026-12-24-v2-task-target-scope.md TS21) ----------------------------------

    fn rules_json() -> serde_json::Value {
        json!({
            "allow": [{"methods": ["GET", "HEAD"], "path": "/repos/acme/**"}],
            "deny": [{"methods": ["*"], "path": "/repos/acme/secrets/**"}]
        })
    }

    fn host_with_requests(requests: serde_json::Value) -> serde_json::Value {
        json!({"entries": [{
            "id": "gh", "host": "api.example.com", "port": 443, "position": "header",
            "base_url_envs": {}, "requests": requests
        }]})
    }

    #[test]
    fn a_catalog_with_requests_on_host_and_public_loads() {
        let catalog = Catalog::from_json(&host_with_requests(rules_json())).unwrap();
        let entry = &catalog.entries[0];
        assert!(entry.has_rules());
        let rules = entry.requests.as_ref().unwrap();
        assert_eq!(rules.allow.as_ref().unwrap().len(), 1);
        assert_eq!(rules.deny.as_ref().unwrap().len(), 1);

        let public = json!({"entries": [{
            "id": "web-public", "public": {"hosts": ["example.org"]}, "requests": rules_json()
        }]});
        let catalog = Catalog::from_json(&public).unwrap();
        assert!(catalog.entries[0].has_rules());

        let plain = Catalog::from_json(&sample_catalog_json()).unwrap();
        assert!(plain.entries.iter().all(|e| !e.has_rules()));
    }

    #[test]
    fn requests_on_a_range_tunnel_tcp_or_verify_entry_fails_the_schema() {
        let r = rules_json();
        let range = json!({"entries": [{"id": "r", "cidr": "192.168.49.0/24", "ports": [80],
            "position": "header", "base_url_envs": {}, "requests": r}]});
        let tunnel = json!({"entries": [{"id": "t", "tunnel_host": "h.example", "tunnel_port": 9, "requests": r}]});
        let tcp = json!({"entries": [{"id": "c", "tcp": {"hosts": ["h.example"], "ports": [22]}, "requests": r}]});
        let verify = json!({"entries": [{"id": "v", "algorithm": "hmac-sha256",
            "credential_ref": {"kind": "Secret", "name": "s", "key": "k"}, "requests": r}]});
        for (name, bad) in [
            ("range", range),
            ("tunnel", tunnel),
            ("tcp", tcp),
            ("verify", verify),
        ] {
            assert!(
                Catalog::from_json(&bad).is_err(),
                "{name} entry with requests must fail"
            );
        }
        // A range entry names the cause legibly.
        let err = Catalog::from_json(&range_with_requests())
            .unwrap_err()
            .to_string();
        assert!(err.contains("requests") && err.contains("\"r\""), "{err}");
    }

    fn range_with_requests() -> serde_json::Value {
        json!({"entries": [{"id": "r", "cidr": "192.168.49.0/24", "ports": [80],
            "position": "header", "base_url_envs": {}, "requests": rules_json()}]})
    }

    #[test]
    fn an_empty_allow_or_deny_list_is_a_schema_error() {
        for bad in [
            json!({"allow": []}),
            json!({"deny": []}),
            json!({}),
            json!({"allow": [], "deny": [{"methods": ["GET"], "path": "/a"}]}),
            json!({"permit": [{"methods": ["GET"], "path": "/a"}]}),
            json!({"allow": [{"methods": [], "path": "/a"}]}),
            json!({"allow": [{"methods": ["get"], "path": "/a"}]}),
            json!({"allow": [{"methods": ["GET"]}]}),
            json!({"allow": [{"methods": ["GET"], "path": "/a", "host": "x"}]}),
        ] {
            assert!(
                Catalog::from_json(&host_with_requests(bad.clone())).is_err(),
                "{bad}"
            );
        }
        for bad in [json!({"allow": []}), json!({"deny": []})] {
            let err = Catalog::from_json(&host_with_requests(bad))
                .unwrap_err()
                .to_string();
            assert!(err.contains("\"gh\""), "{err}");
        }
        let too_many: Vec<_> = (0..65)
            .map(|i| json!({"methods": ["GET"], "path": format!("/p{i}")}))
            .collect();
        assert!(Catalog::from_json(&host_with_requests(json!({"allow": too_many}))).is_err());
        let sixty_four: Vec<_> = (0..64)
            .map(|i| json!({"methods": ["GET"], "path": format!("/p{i}")}))
            .collect();
        assert!(Catalog::from_json(&host_with_requests(json!({"allow": sixty_four}))).is_ok());
    }

    #[test]
    fn a_bad_rule_path_fails_the_load_with_the_entry_named() {
        for path in [
            "no-slash",
            "/a*",
            "/a/**/b/**/c/**",
            "/a%2f",
            "/a/./b",
            "/a/../b",
            "/a//b",
            "//a",
            "/.",
        ] {
            let bad = host_with_requests(json!({"deny": [{"methods": ["GET"], "path": path}]}));
            let err = Catalog::from_json(&bad).unwrap_err().to_string();
            assert!(err.contains("gh"), "{path}: {err}");
        }
        let long = format!("/{}", "a".repeat(256));
        let bad = host_with_requests(json!({"allow": [{"methods": ["GET"], "path": long}]}));
        assert!(Catalog::from_json(&bad).is_err());
        let ok_len = format!("/{}", "a".repeat(255));
        let ok = host_with_requests(json!({"allow": [{"methods": ["GET"], "path": ok_len}]}));
        assert!(Catalog::from_json(&ok).is_ok());
    }

    #[test]
    fn a_catalog_without_requests_serialises_byte_identically() {
        // Golden text of a catalog that predates the member: no `requests` key, same member order.
        let catalog = Catalog::from_json(&sample_catalog_json()).unwrap();
        let golden = concat!(
            r#"{"entries":[{"id":"anthropic","host":"api.anthropic.com","port":443,"scheme":"https","#,
            r#""position":"header","base_url_envs":{"ANTHROPIC_BASE_URL":"http://broker/anthropic"},"#,
            r#""credential_ref":{"kind":"Secret","name":"anthropic-key","key":"api-key"},"websocket":false},"#,
            r#"{"id":"web","host":"example.com","port":443,"scheme":"https","position":"header","#,
            r#""base_url_envs":{},"credential_ref":null,"websocket":false}]}"#
        );
        assert_eq!(serde_json::to_string(&catalog).unwrap(), golden);
        // With rules the member round-trips in canonical form.
        let with = Catalog::from_json(&host_with_requests(rules_json())).unwrap();
        let back: Catalog = serde_json::from_str(&serde_json::to_string(&with).unwrap()).unwrap();
        assert_eq!(with, back);
        assert_eq!(
            serde_json::to_value(&with).unwrap()["entries"][0]["requests"],
            with.entries[0].requests.as_ref().unwrap().canonical_json()
        );
    }
}
