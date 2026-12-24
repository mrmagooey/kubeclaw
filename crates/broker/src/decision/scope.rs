//! The task target scope matching core (docs/specs/2026-12-24-v2-task-target-scope.md TS14 to TS20, TS22): which
//! destinations, ports and requests a scoped token may reach, and which resolved addresses may be dialled. Pure: no
//! state, no I/O, no logging. The wiring in the decision paths calls `admit` or `admit_ip` before any secret read or
//! resolution and `filter_dial` on the pinned list, and dials only the `DialList` that comes back.
//!
//! Every function works on the canonical host (`crate::scope::canonical_host`), never on a raw authority, and
//! `Admit::host` returns that canonical host so the caller dials what was admitted.

use std::net::{IpAddr, SocketAddr};

use uuid::Uuid;

use axum::http::{Method, StatusCode};

use super::requests::{self, List, RuleVerdict};
use super::verdict::{Deny, Route};
use crate::catalog::CatalogEntry;
use crate::connect::{audit_public_connect, audit_tunnel, ConnectKind};
use crate::egress_report::{host_port, Reason, RefusalNote, Who};
use crate::proxy::{audit_line, public_audit_line, PublicDecision};
use crate::scope::{canonical_host, Target, TargetKind, TargetScope};
use crate::token::Claims;

/// What a decision knows about the task scope of the token it is deciding for.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ScopeView<'a> {
    Unscoped,
    Scoped { root: Uuid, scope: &'a TargetScope },
}

impl<'a> ScopeView<'a> {
    /// Derived from `Claims.tsc` and nothing else: `Unscoped` only when `tsc` is `None`, whatever `typ` says. A root
    /// that does not parse (verify refuses such a token before this runs) stays `Scoped` with the nil id.
    pub(crate) fn of(claims: &'a Claims) -> ScopeView<'a> {
        match &claims.tsc {
            None => ScopeView::Unscoped,
            Some(t) => ScopeView::Scoped {
                root: Uuid::parse_str(&t.root).unwrap_or(Uuid::nil()),
                scope: &t.scope,
            },
        }
    }

    /// The view for a request that may carry no token (an entry that needs none): no claims is unscoped, claims go
    /// through `of`.
    pub(crate) fn of_claims(claims: Option<&'a Claims>) -> ScopeView<'a> {
        claims.map_or(ScopeView::Unscoped, ScopeView::of)
    }

    /// The scope root for an audit line; empty when unscoped.
    pub(crate) fn root_str(&self) -> String {
        match self {
            ScopeView::Unscoped => String::new(),
            ScopeView::Scoped { root, .. } => root.to_string(),
        }
    }
}

/// What kind of destination is being checked: an HTTP request (rules see a method and a path) or a CONNECT (no path).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DestKind {
    Http,
    Connect,
}

/// Which layer's rules refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layer {
    Scope,
    Catalog,
}

/// The rule behind a `path_not_allowed`: `deny:<n>` (zero-based index into the canonical list), `allow-miss` or
/// `hygiene:<kind>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuleRef {
    pub layer: Layer,
    pub rule: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ScopeRefusal {
    OutOfScope,
    PathNotAllowed(RuleRef),
}

/// The targets that admit a destination, path rules already applied. Only `admit` and `admit_ip` build one, and
/// `filter_dial` is the only way from it to addresses.
#[derive(Debug)]
pub(crate) struct Admit<'a> {
    host: String,
    /// The admitted port: a survivor on any other port is dropped by `filter_dial`.
    port: u16,
    /// An unscoped view: `filter_dial` returns the survivors untouched. Callers skip the scope phase for unscoped
    /// tokens; this only keeps the type total.
    passthrough: bool,
    /// A name target allows: the resolved addresses are not filtered.
    name_matched: bool,
    /// CIDR targets that allow (path rules applied): the resolved addresses must lie inside one.
    cidr: Vec<&'a Target>,
    /// CIDR targets whose path rules denied, with the rule, so an empty filtered list can say `path_not_allowed`.
    cidr_denied: Vec<(&'a Target, RuleRef)>,
    /// The first rule denial seen, if any.
    rule_denied: Option<RuleRef>,
}

impl<'a> Admit<'a> {
    /// The canonical host to resolve and dial (an IP literal in its canonical text).
    pub(crate) fn host(&self) -> &str {
        &self.host
    }

    /// The port that was admitted (and that every dialled address must carry).
    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    pub(crate) fn name_matched(&self) -> bool {
        self.name_matched
    }

    pub(crate) fn cidr(&self) -> &[&'a Target] {
        &self.cidr
    }

    pub(crate) fn cidr_denied(&self) -> &[(&'a Target, RuleRef)] {
        &self.cidr_denied
    }

    pub(crate) fn rule_denied(&self) -> Option<&RuleRef> {
        self.rule_denied.as_ref()
    }
}

/// The addresses a scoped call may dial: the output of `filter_dial`, every address folded (IPv4-mapped IPv6 is IPv4),
/// in answer order. The inner list is private so a caller cannot dial anything else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DialList(Vec<SocketAddr>);

impl DialList {
    pub(crate) fn addrs(&self) -> &[SocketAddr] {
        &self.0
    }

    pub(crate) fn into_addrs(self) -> Vec<SocketAddr> {
        self.0
    }
}

type Req<'r> = Option<(&'r str, &'r str)>;

/// What one target says about this request: allowed, or denied by a rule. `None` when the target is not eligible
/// (a CONNECT cannot satisfy path rules unless the target opts in with `connect`).
fn target_verdict(t: &Target, kind: DestKind, req: Req<'_>) -> Option<Result<(), RuleRef>> {
    let Some(rules) = &t.requests else {
        return Some(Ok(()));
    };
    if kind == DestKind::Connect {
        return t.connect.then_some(Ok(()));
    }
    let Some((method, path)) = req else {
        // An HTTP decision without a request cannot satisfy rules: refuse rather than guess.
        return Some(Err(rule("allow-miss")));
    };
    if let Some(h) = requests::hygiene_refusal(path) {
        return Some(Err(rule(format!("hygiene:{h}"))));
    }
    Some(match requests::evaluate(rules, method, path) {
        RuleVerdict::Allow => Ok(()),
        RuleVerdict::AllowMiss => Err(rule("allow-miss")),
        RuleVerdict::Deny { list, index } => Err(rule(match list {
            List::Deny => format!("deny:{index}"),
            // `evaluate` reports only deny-list hits as `Deny`; this arm is unreachable today and kept total.
            List::Allow => format!("allow:{index}"),
        })),
    })
}

fn rule(text: impl Into<String>) -> RuleRef {
    RuleRef {
        layer: Layer::Scope,
        rule: text.into(),
    }
}

/// Fold an IPv4-mapped IPv6 address to IPv4 so a CIDR or deny check sees the address that would be dialled.
fn fold(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

fn is_cidr(t: &Target) -> bool {
    matches!(t.kind, TargetKind::Cidr(_))
}

fn in_cidr(t: &Target, ip: IpAddr) -> bool {
    matches!(&t.kind, TargetKind::Cidr(net) if net.contains(&fold(ip)))
}

/// Admit a destination by name (or a numeric host, which is handed to `admit_ip`). `host` is canonicalised here; an
/// authority, an empty or an unparsable host is `OutOfScope`. No name target and no CIDR target for the port is
/// `OutOfScope` before any resolution.
pub(crate) fn admit<'a>(
    view: &ScopeView<'a>,
    kind: DestKind,
    host: &str,
    port: u16,
    req: Req<'_>,
) -> Result<Admit<'a>, ScopeRefusal> {
    let ScopeView::Scoped { scope, .. } = view else {
        return Ok(unscoped(host, port));
    };
    let Some(canon) = canonical_host(host) else {
        return Err(ScopeRefusal::OutOfScope);
    };
    if let Ok(ip) = canon.parse::<IpAddr>() {
        return admit_ip(view, kind, ip, port, req);
    }
    let (mut name_ok, mut cidr, mut cidr_denied, mut first_denied) = (false, vec![], vec![], None);
    let mut name_denied: Option<RuleRef> = None;
    for t in &scope.targets {
        let candidate = if is_cidr(t) {
            t.ports.contains(port)
        } else {
            t.admits_name(&canon, port)
        };
        if !candidate {
            continue;
        }
        match target_verdict(t, kind, req) {
            None => {}
            Some(Ok(())) if is_cidr(t) => cidr.push(t),
            Some(Ok(())) => name_ok = true,
            Some(Err(r)) if is_cidr(t) => {
                first_denied.get_or_insert_with(|| r.clone());
                cidr_denied.push((t, r));
            }
            Some(Err(r)) => {
                first_denied.get_or_insert_with(|| r.clone());
                name_denied.get_or_insert(r);
            }
        }
    }
    if !name_ok && cidr.is_empty() && cidr_denied.is_empty() {
        return Err(match name_denied {
            Some(r) => ScopeRefusal::PathNotAllowed(r),
            None => ScopeRefusal::OutOfScope,
        });
    }
    if !name_ok && cidr.is_empty() {
        // A name target that denies is a certain refusal whatever the name resolves to.
        if let Some(r) = name_denied {
            return Err(ScopeRefusal::PathNotAllowed(r));
        }
    }
    Ok(Admit {
        host: canon,
        port,
        passthrough: false,
        name_matched: name_ok,
        cidr,
        cidr_denied,
        rule_denied: first_denied,
    })
}

/// Admit an IP literal: CIDR targets only. A mapped IPv6 literal is the IPv4 address.
pub(crate) fn admit_ip<'a>(
    view: &ScopeView<'a>,
    kind: DestKind,
    ip: IpAddr,
    port: u16,
    req: Req<'_>,
) -> Result<Admit<'a>, ScopeRefusal> {
    let ip = fold(ip);
    let ScopeView::Scoped { scope, .. } = view else {
        return Ok(unscoped(&ip.to_string(), port));
    };
    let (mut cidr, mut denied) = (vec![], vec![]);
    for t in scope
        .targets
        .iter()
        .filter(|t| in_cidr(t, ip) && t.ports.contains(port))
    {
        match target_verdict(t, kind, req) {
            None => {}
            Some(Ok(())) => cidr.push(t),
            Some(Err(r)) => denied.push((t, r)),
        }
    }
    if cidr.is_empty() {
        return Err(match denied.into_iter().next() {
            Some((_, r)) => ScopeRefusal::PathNotAllowed(r),
            None => ScopeRefusal::OutOfScope,
        });
    }
    Ok(Admit {
        host: ip.to_string(),
        port,
        passthrough: false,
        name_matched: false,
        cidr,
        cidr_denied: denied.clone(),
        rule_denied: denied.into_iter().next().map(|(_, r)| r),
    })
}

/// An unscoped view admits everything and filters nothing; callers normally skip the scope phase entirely.
fn unscoped<'a>(host: &str, port: u16) -> Admit<'a> {
    Admit {
        host: host.to_string(),
        port,
        passthrough: true,
        name_matched: true,
        cidr: vec![],
        cidr_denied: vec![],
        rule_denied: None,
    }
}

/// The address phase (spec 6.5): with a name target the survivors stand; otherwise only addresses inside an allowing
/// CIDR target do. Every address is folded first, so an IPv4-mapped answer is checked and dialled as IPv4. An empty
/// result is `PathNotAllowed` when a survivor lies in a CIDR target whose rules denied, else `OutOfScope`.
pub(crate) fn filter_dial(
    admit: &Admit<'_>,
    survivors: Vec<SocketAddr>,
) -> Result<DialList, ScopeRefusal> {
    if admit.passthrough {
        return Ok(DialList(survivors));
    }
    let folded: Vec<SocketAddr> = survivors
        .into_iter()
        .filter(|a| a.port() == admit.port)
        .map(|a| SocketAddr::new(fold(a.ip()), a.port()))
        .collect();
    if admit.name_matched {
        return Ok(DialList(folded));
    }
    let kept: Vec<SocketAddr> = folded
        .iter()
        .copied()
        .filter(|a| admit.cidr.iter().any(|t| in_cidr(t, a.ip())))
        .collect();
    if !kept.is_empty() {
        return Ok(DialList(kept));
    }
    let denial = admit
        .cidr_denied
        .iter()
        .find(|(t, _)| folded.iter().any(|a| in_cidr(t, a.ip())));
    Err(match denial {
        Some((_, r)) => ScopeRefusal::PathNotAllowed(r.clone()),
        None => ScopeRefusal::OutOfScope,
    })
}

/// What an admitted HTTP request carries on to the address phase: the targets that admit it (the only way to a dial
/// list is `filter_dial` on this) and whether any rule applied (the method-override headers are then removed).
pub(crate) struct HttpGate<'a> {
    pub admit: Admit<'a>,
    pub rules_apply: bool,
}

/// Whether the scoped view has a target carrying request rules.
fn scope_has_rules(view: &ScopeView<'_>) -> bool {
    match view {
        ScopeView::Unscoped => false,
        ScopeView::Scoped { scope, .. } => scope.targets.iter().any(|t| t.requests.is_some()),
    }
}

/// The name, port and path gate of an HTTP request, run before any secret read or resolution (TS14): hygiene when any
/// rule applies, then the entry's catalog rules (layer `catalog`), then the scope's name, port and path rules (layer
/// `scope`). `raw_path` is the path as the client sent it after entry removal; `serialised_path` the path as it will go
/// on the wire (dot segments removed, no query), which is what the rules match. Every refusal goes through `refuse`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn gate_http<'a>(
    view: &ScopeView<'a>,
    entry: &CatalogEntry,
    method: &Method,
    raw_path: &str,
    serialised_path: &str,
    host: &str,
    port: u16,
    who: Who<'_>,
    route: Route,
) -> Result<HttpGate<'a>, Deny> {
    let method = method.as_str();
    let dest = host_port(host, port);
    let rules_apply = entry.has_rules() || scope_has_rules(view);
    let refuse_here = |refusal: &ScopeRefusal, layer: Layer| {
        refuse(who, route, &entry.id, &dest, refusal, layer, method)
    };
    if rules_apply {
        if let Some(h) = requests::hygiene_refusal(raw_path) {
            // The scope's rules are read first (TS14), so a request refused before either layer ran is the scope's when
            // the scope has rules, else the catalog's.
            let layer = if scope_has_rules(view) {
                Layer::Scope
            } else {
                Layer::Catalog
            };
            let rule = RuleRef {
                layer,
                rule: format!("hygiene:{h}"),
            };
            return Err(refuse_here(&ScopeRefusal::PathNotAllowed(rule), layer));
        }
    }
    // The scope's name, port and path rules first (TS14), then the entry's own rules: a destination outside the scope is
    // out of scope whatever the entry's rules say.
    let admit = admit(
        view,
        DestKind::Http,
        host,
        port,
        Some((method, serialised_path)),
    )
    .map_err(|refusal| refuse_here(&refusal, Layer::Scope))?;
    if let Some(rules) = &entry.requests {
        let rule = match requests::evaluate(rules, method, serialised_path) {
            RuleVerdict::Allow => None,
            RuleVerdict::AllowMiss => Some("allow-miss".to_string()),
            RuleVerdict::Deny { list, index } => {
                debug_assert_eq!(list, List::Deny, "evaluate reports only deny hits");
                Some(format!("deny:{index}"))
            }
        };
        if let Some(rule) = rule {
            let rule = RuleRef {
                layer: Layer::Catalog,
                rule,
            };
            return Err(refuse_here(
                &ScopeRefusal::PathNotAllowed(rule),
                Layer::Catalog,
            ));
        }
    }
    Ok(HttpGate { admit, rules_apply })
}

/// The gate of a dynamic `/s/` request (docs/specs/2026-12-24-v2-task-target-scope.md TS14, TS19): hygiene on the raw
/// forwarded path when the scope has rules, then the scope's name, port and path rules for the descriptor's host and
/// port. The rules read the serialised path as forwarded upstream (`path_prefix` included). A dynamic service has no
/// catalog rules. Refusals are audited and counted here, before any secret read or resolution.
#[allow(clippy::too_many_arguments)]
pub(crate) fn gate_dynamic<'a>(
    view: &ScopeView<'a>,
    method: &Method,
    raw_path: &str,
    serialised_path: &str,
    host: &str,
    port: u16,
    who: Who<'_>,
    entry: &str,
    ids: DynamicIds<'_>,
) -> Result<HttpGate<'a>, Deny> {
    let method = method.as_str();
    let dest = host_port(host, port);
    let rules_apply = scope_has_rules(view);
    let refuse_here = |refusal: &ScopeRefusal| {
        refuse_dynamic(who, entry, ids, &dest, refusal, Layer::Scope, method)
    };
    if rules_apply {
        if let Some(h) = requests::hygiene_refusal(raw_path) {
            let rule = RuleRef {
                layer: Layer::Scope,
                rule: format!("hygiene:{h}"),
            };
            return Err(refuse_here(&ScopeRefusal::PathNotAllowed(rule)));
        }
    }
    let admit = admit(
        view,
        DestKind::Http,
        host,
        port,
        Some((method, serialised_path)),
    )
    .map_err(|refusal| refuse_here(&refusal))?;
    Ok(HttpGate { admit, rules_apply })
}

/// The gate of a public or tcp CONNECT (TS14, TS16, TS19): the authority's host and port against the scope's name and
/// CIDR targets; a target with `requests` and without `connect: true` is ineligible. The returned `Admit` carries the
/// canonical host the caller must resolve and dial. A refusal is `Deny::empty` with the CONNECT audit line.
pub(crate) fn gate_connect<'a>(
    view: &ScopeView<'a>,
    host: &str,
    port: u16,
    who: Who<'_>,
    kind: ConnectKind,
) -> Result<Admit<'a>, Deny> {
    admit(view, DestKind::Connect, host, port, None).map_err(|refusal| {
        refuse_connect(
            who,
            kind,
            "unknown",
            &host_port(host, port),
            &refusal,
            Layer::Scope,
        )
    })
}

/// The ONE function that refuses a request for the task target scope or for request rules (docs/specs/2026-12-24-v2-task-target-scope.md
/// TS24, TS25, TS30): it writes the audit line through the route's own formatter (which also queues the egress event, `dest` being
/// `host:port`), counts `kubeclaw_broker_scope_refusals_total{reason,layer}` and returns the 403 `Deny`. There is no parameter for a
/// path or query, so none can reach a line, an event or a label; `method` is the only request-influenced field and is escaped when
/// written. `layer` names whose rules refused a `PathNotAllowed`; an `OutOfScope` is always the scope's. A CONNECT route
/// (`Tunnel`, `PublicConnect`) keeps its empty refusal body.
pub(crate) fn refuse(
    who: Who<'_>,
    route: Route,
    entry: &str,
    dest: &str,
    refusal: &ScopeRefusal,
    layer: Layer,
    method: &str,
) -> Deny {
    let site = Site {
        route,
        entry,
        dest,
        extra: Extra::None,
    };
    refuse_with(who, site, refusal, layer, method)
}

/// `refuse` for a CONNECT with the `kind=` of its audit line (`tcp` entries refuse like `public` ones).
pub(crate) fn refuse_connect(
    who: Who<'_>,
    kind: ConnectKind,
    entry: &str,
    dest: &str,
    refusal: &ScopeRefusal,
    layer: Layer,
) -> Deny {
    let site = Site {
        route: Route::PublicConnect,
        entry,
        dest,
        extra: Extra::Connect(kind),
    };
    refuse_with(who, site, refusal, layer, "CONNECT")
}

/// The `pri` identity and owner a dynamic-service audit line names.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DynamicIds<'a> {
    pub pri: &'a str,
    pub owner: Option<uuid::Uuid>,
}

/// `refuse` for a dynamic-service request, whose audit line also names the `pri` identity and the owner.
pub(crate) fn refuse_dynamic(
    who: Who<'_>,
    entry: &str,
    dynamic: DynamicIds<'_>,
    dest: &str,
    refusal: &ScopeRefusal,
    layer: Layer,
    method: &str,
) -> Deny {
    let site = Site {
        route: Route::Dynamic,
        entry,
        dest,
        extra: Extra::Dynamic(dynamic),
    };
    refuse_with(who, site, refusal, layer, method)
}

/// What a route's own formatter needs beyond the common arguments.
enum Extra<'a> {
    None,
    Connect(ConnectKind),
    Dynamic(DynamicIds<'a>),
}

/// Where a refusal happened: the route (which picks the audit formatter), the entry and the attempted `host:port`.
struct Site<'a> {
    route: Route,
    entry: &'a str,
    dest: &'a str,
    extra: Extra<'a>,
}

fn refuse_with(
    who: Who<'_>,
    site: Site<'_>,
    refusal: &ScopeRefusal,
    layer: Layer,
    method: &str,
) -> Deny {
    let Site {
        route,
        entry,
        dest,
        extra,
    } = site;
    let (reason, layer, body, note) = match refusal {
        ScopeRefusal::OutOfScope => (
            Reason::OutOfScope,
            Layer::Scope,
            "destination outside the task target scope",
            None,
        ),
        ScopeRefusal::PathNotAllowed(rule) => {
            let (word, body) = match layer {
                Layer::Scope => ("scope", "request not allowed by the task target scope"),
                Layer::Catalog => ("catalog", "request not allowed by entry policy"),
            };
            let note = RefusalNote {
                layer: word,
                method: method.to_string(),
                rule: rule.rule.clone(),
            };
            (Reason::PathNotAllowed, layer, body, Some(note))
        }
    };
    let who = match &note {
        Some(n) => who.with_note(n),
        None => who,
    };
    write_refusal_line(who, route, entry, dest, reason, extra);
    let layer_word = match layer {
        Layer::Scope => "scope",
        Layer::Catalog => "catalog",
    };
    crate::metrics::scope_refusal(reason.as_str(), layer_word);
    match route {
        Route::Tunnel | Route::PublicConnect => Deny::empty(StatusCode::FORBIDDEN, reason),
        _ => Deny::text(StatusCode::FORBIDDEN, body, reason),
    }
}

/// The audit line (and, through the formatter, the egress event) of a refusal, in the route's own format.
fn write_refusal_line(
    who: Who<'_>,
    route: Route,
    entry: &str,
    dest: &str,
    reason: Reason,
    extra: Extra<'_>,
) {
    let denied = Some(reason);
    match route {
        Route::Static => audit_line(who, entry, dest, "denied", denied),
        Route::Public => {
            let (host, port) = split_dest(dest);
            public_audit_line(who, entry, host, port, PublicDecision::Denied, None, denied);
        }
        Route::Dynamic => {
            let svc = entry
                .strip_prefix("svc:")
                .and_then(|s| s.parse().ok())
                .unwrap_or_default();
            let (pri, owner) = match extra {
                Extra::Dynamic(d) => (d.pri, d.owner),
                _ => ("", None),
            };
            crate::dynamic::audit_who(who, pri, svc, owner, dest, "denied", denied);
        }
        Route::Tunnel => audit_tunnel("connect", who, entry, dest, "denied", denied),
        Route::WebSocket => audit_tunnel("ws", who, entry, dest, "denied", denied),
        Route::PublicConnect => {
            let kind = match extra {
                Extra::Connect(k) => k,
                _ => ConnectKind::Public,
            };
            // The requested `host:port` is what an operator needs; no address was pinned, so `dest` is `-`.
            audit_public_connect(kind, who, entry, dest, "-", "denied", denied);
        }
    }
}

/// `host:port` as host and port (an IPv6 literal unbracketed); no port when `dest` has none.
fn split_dest(dest: &str) -> (&str, Option<u16>) {
    match dest.rsplit_once(':') {
        Some((host, port)) => match port.parse() {
            Ok(p) => (host.trim_start_matches('[').trim_end_matches(']'), Some(p)),
            Err(_) => (dest, None),
        },
        None => (dest, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scope::TargetScope;
    use crate::token::{Claims, TaskScopeClaim};
    use serde_json::json;
    use std::net::{IpAddr, SocketAddr};

    const ROOT: &str = "7d0b6a52-5f0e-4f6c-9d57-0a1f6d3c2b11";

    fn scope(v: serde_json::Value) -> TargetScope {
        TargetScope::parse(&json!({ "targets": v })).unwrap()
    }

    fn claims(tsc: Option<TaskScopeClaim>) -> Claims {
        Claims {
            sub: "s".into(),
            workload: "w".into(),
            creds: vec![],
            exp: 0,
            typ: "broker".into(),
            pri: String::new(),
            svc: vec![],
            svc_exp: 0,
            tid: String::new(),
            tsc,
        }
    }

    fn view(s: &TargetScope) -> ScopeView<'_> {
        ScopeView::Scoped {
            root: ROOT.parse().unwrap(),
            scope: s,
        }
    }

    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn ok(r: Result<Admit<'_>, ScopeRefusal>) -> Admit<'_> {
        r.unwrap_or_else(|e| panic!("refused: {e:?}"))
    }

    #[test]
    fn name_target_admits_and_the_rest_is_out_of_scope() {
        let s = scope(json!([{"host": "api.example.com"}, {"host": "*.cdn.example.com"}]));
        let v = view(&s);
        assert!(ok(admit(&v, DestKind::Http, "api.example.com", 443, None)).name_matched);
        assert!(ok(admit(&v, DestKind::Http, "a.b.cdn.example.com", 80, None)).name_matched);
        for (h, p) in [
            ("cdn.example.com", 443),
            ("other.example.com", 443),
            ("api.example.com", 8443),
            ("", 443),
            ("api.example.com:443", 443),
        ] {
            assert!(
                matches!(
                    admit(&v, DestKind::Http, h, p, None),
                    Err(ScopeRefusal::OutOfScope)
                ),
                "{h}:{p}"
            );
        }
    }

    #[test]
    fn default_ports_are_80_and_443() {
        let s = scope(json!([{"host": "a.example.com"}]));
        let v = view(&s);
        for p in [80, 443] {
            assert!(admit(&v, DestKind::Http, "a.example.com", p, None).is_ok());
        }
        for p in [0, 22, 8080] {
            assert!(admit(&v, DestKind::Http, "a.example.com", p, None).is_err());
        }
    }

    #[test]
    fn two_targets_are_a_union() {
        let s = scope(json!([
            {"host": "a.example.com", "requests": {"deny": [{"methods": ["*"], "path": "/**"}]}},
            {"host": "*.example.com"}
        ]));
        let v = view(&s);
        // the first target denies everything, the second allows it: union allows
        let a = ok(admit(
            &v,
            DestKind::Http,
            "a.example.com",
            443,
            Some(("GET", "/x")),
        ));
        assert!(a.name_matched);
        // the denying target alone: path_not_allowed with its rule
        let s2 = scope(json!([
            {"host": "a.example.com", "requests": {"deny": [{"methods": ["*"], "path": "/**"}]}}
        ]));
        match admit(
            &view(&s2),
            DestKind::Http,
            "a.example.com",
            443,
            Some(("GET", "/x")),
        ) {
            Err(ScopeRefusal::PathNotAllowed(r)) => {
                assert_eq!(r.layer, Layer::Scope);
                assert_eq!(r.rule, "deny:0");
            }
            other => panic!("{other:?}"),
        }
        // an allow list that misses, and a hygiene refusal
        let s3 = scope(json!([
            {"host": "a.example.com", "requests": {"allow": [{"methods": ["GET"], "path": "/ok"}]}}
        ]));
        let v3 = view(&s3);
        for (m, p, want) in [
            ("POST", "/ok", "allow-miss"),
            ("GET", "/a%2fb", "hygiene:encoded_separator"),
        ] {
            match admit(&v3, DestKind::Http, "a.example.com", 443, Some((m, p))) {
                Err(ScopeRefusal::PathNotAllowed(r)) => assert_eq!(r.rule, want),
                other => panic!("{other:?}"),
            }
        }
        assert!(admit(
            &v3,
            DestKind::Http,
            "a.example.com",
            443,
            Some(("GET", "/ok"))
        )
        .is_ok());
    }

    #[test]
    fn a_target_with_requests_needs_connect_for_connect() {
        let rules = json!({"allow": [{"methods": ["GET"], "path": "/**"}]});
        let s = scope(json!([{"host": "a.example.com", "requests": rules}]));
        assert!(matches!(
            admit(&view(&s), DestKind::Connect, "a.example.com", 443, None),
            Err(ScopeRefusal::OutOfScope)
        ));
        let s = scope(json!([{"host": "a.example.com", "requests": rules, "connect": true}]));
        assert!(admit(&view(&s), DestKind::Connect, "a.example.com", 443, None).is_ok());
        // a target without requests allows CONNECT
        let s = scope(json!([{"host": "a.example.com"}]));
        assert!(admit(&view(&s), DestKind::Connect, "a.example.com", 443, None).is_ok());
    }

    #[test]
    fn range_literal_is_checked_against_cidr_targets() {
        let s = scope(json!([{"cidr": "10.1.0.0/16"}, {"host": "a.example.com"}]));
        let v = view(&s);
        let ip = |t: &str| t.parse::<IpAddr>().unwrap();
        assert!(admit_ip(&v, DestKind::Http, ip("10.1.2.3"), 443, None).is_ok());
        assert!(matches!(
            admit_ip(&v, DestKind::Http, ip("10.2.0.1"), 443, None),
            Err(ScopeRefusal::OutOfScope)
        ));
        assert!(matches!(
            admit_ip(&v, DestKind::Http, ip("10.1.2.3"), 8080, None),
            Err(ScopeRefusal::OutOfScope)
        ));
        // a mapped literal is the IPv4 address
        assert!(admit_ip(&v, DestKind::Http, ip("::ffff:10.1.2.3"), 443, None).is_ok());
        // a name target never admits a literal
        let s2 = scope(json!([{"host": "a.example.com"}]));
        assert!(admit_ip(&view(&s2), DestKind::Http, ip("10.1.2.3"), 443, None).is_err());
        // path rules apply to a literal in a CIDR target
        let s3 = scope(json!([{"cidr": "10.1.0.0/16",
            "requests": {"deny": [{"methods": ["*"], "path": "/x"}]}}]));
        assert!(matches!(
            admit_ip(
                &view(&s3),
                DestKind::Http,
                ip("10.1.2.3"),
                443,
                Some(("GET", "/x"))
            ),
            Err(ScopeRefusal::PathNotAllowed(_))
        ));
    }

    #[test]
    fn cidr_filters_the_pinned_dial_list() {
        let s = scope(json!([{"cidr": "10.1.0.0/16"}, {"cidr": "2001:db8::/32"}]));
        let v = view(&s);
        let a = ok(admit(&v, DestKind::Http, "svc.example.net", 443, None));
        assert!(!a.name_matched);
        let got = filter_dial(
            &a,
            vec![
                sa("10.1.0.5:443"),
                sa("192.0.2.1:443"),
                sa("[2001:db8::1]:443"),
                sa("[2001:4860::1]:443"),
            ],
        )
        .unwrap();
        assert_eq!(got.addrs(), [sa("10.1.0.5:443"), sa("[2001:db8::1]:443")]);
    }

    #[test]
    fn an_empty_filtered_list_is_out_of_scope_and_a_path_denial_is_path_not_allowed() {
        let s = scope(json!([{"cidr": "10.1.0.0/16"}]));
        let a = ok(admit(&view(&s), DestKind::Http, "x.example.net", 443, None));
        assert!(matches!(
            filter_dial(&a, vec![sa("192.0.2.1:443")]),
            Err(ScopeRefusal::OutOfScope)
        ));
        assert!(matches!(
            filter_dial(&a, vec![]),
            Err(ScopeRefusal::OutOfScope)
        ));
        // the only CIDR target denies this request
        let s = scope(json!([{"cidr": "10.1.0.0/16",
            "requests": {"deny": [{"methods": ["*"], "path": "/x"}]}}]));
        let v = view(&s);
        let a = ok(admit(
            &v,
            DestKind::Http,
            "x.example.net",
            443,
            Some(("GET", "/x")),
        ));
        assert!(a.cidr.is_empty());
        match filter_dial(&a, vec![sa("10.1.0.9:443"), sa("192.0.2.1:443")]) {
            Err(ScopeRefusal::PathNotAllowed(r)) => assert_eq!(r.rule, "deny:0"),
            other => panic!("{other:?}"),
        }
        // no survivor inside the denying CIDR: out_of_scope, not a path denial
        assert!(matches!(
            filter_dial(&a, vec![sa("192.0.2.1:443")]),
            Err(ScopeRefusal::OutOfScope)
        ));
        // a second CIDR target that allows keeps its own addresses
        let s = scope(json!([
            {"cidr": "10.1.0.0/16", "requests": {"deny": [{"methods": ["*"], "path": "/x"}]}},
            {"cidr": "10.2.0.0/16"}
        ]));
        let a = ok(admit(
            &view(&s),
            DestKind::Http,
            "x.example.net",
            443,
            Some(("GET", "/x")),
        ));
        let got = filter_dial(&a, vec![sa("10.1.0.9:443"), sa("10.2.0.9:443")]).unwrap();
        assert_eq!(got.addrs(), [sa("10.2.0.9:443")]);
    }

    #[test]
    fn the_filtered_list_keeps_answer_order_and_ports() {
        let s = scope(json!([{"cidr": "10.0.0.0/8", "ports": [443, 8443]}]));
        let a = ok(admit(
            &view(&s),
            DestKind::Http,
            "x.example.net",
            8443,
            None,
        ));
        let input = vec![
            sa("10.9.9.9:8443"),
            sa("10.1.1.1:8443"),
            sa("10.5.5.5:8443"),
        ];
        let got = filter_dial(&a, input.clone()).unwrap();
        assert_eq!(got.into_addrs(), input);
    }

    #[test]
    fn a_name_target_admits_whatever_the_name_resolves_to() {
        let s = scope(json!([{"host": "a.example.com"}]));
        let a = ok(admit(&view(&s), DestKind::Http, "a.example.com", 443, None));
        let input = vec![sa("192.0.2.1:443"), sa("[2001:4860::1]:443")];
        assert_eq!(filter_dial(&a, input.clone()).unwrap().into_addrs(), input);
    }

    #[test]
    fn host_destination_is_canonicalised_before_matching() {
        let s = scope(
            json!([{"host": "a.example.com"}, {"host": "bücher.example"}, {"cidr": "127.0.0.0/8"}]),
        );
        let v = view(&s);
        for h in [
            "A.Example.COM",
            "a.example.com.",
            "xn--bcher-kva.example",
            "BÜCHER.example",
        ] {
            assert!(admit(&v, DestKind::Http, h, 443, None).is_ok(), "{h}");
        }
        // a numeric spelling is an address: it matches only the CIDR target
        let a = ok(admit(&v, DestKind::Http, "0x7f.1", 443, None));
        assert!(!a.name_matched);
        assert_eq!(a.cidr.len(), 1);
        assert_eq!(a.host(), "127.0.0.1");
        let s2 = scope(json!([{"host": "a.example.com"}]));
        assert!(admit(&view(&s2), DestKind::Http, "0x7f.1", 443, None).is_err());
        // the canonical host is what the caller dials
        assert_eq!(
            ok(admit(&v, DestKind::Http, "A.Example.COM.", 443, None)).host(),
            "a.example.com"
        );
        // an authority is not a host
        for h in ["a.example.com:443", "a.example.com/x", "u@a.example.com"] {
            assert!(admit(&v, DestKind::Http, h, 443, None).is_err(), "{h}");
        }
    }

    #[test]
    fn mapped_answers_are_folded_before_the_cidr_check() {
        // `::/32` must not admit `::ffff:10.0.0.1` (that is IPv4 10.0.0.1)
        let s = scope(json!([{"cidr": "::/32"}]));
        let a = ok(admit(&view(&s), DestKind::Http, "x.example.net", 443, None));
        assert!(matches!(
            filter_dial(&a, vec![sa("[::ffff:10.0.0.1]:443")]),
            Err(ScopeRefusal::OutOfScope)
        ));
        // an IPv4 target admits the mapped form, and the dial list carries the IPv4 address
        let s = scope(json!([{"cidr": "10.0.0.0/8"}]));
        let a = ok(admit(&view(&s), DestKind::Http, "x.example.net", 443, None));
        let got = filter_dial(&a, vec![sa("[::ffff:10.0.0.1]:443")]).unwrap();
        assert_eq!(got.addrs(), [sa("10.0.0.1:443")]);
        // a deny rule on an IPv4 CIDR sees the mapped answer
        let s = scope(json!([{"cidr": "10.0.0.0/8",
            "requests": {"deny": [{"methods": ["*"], "path": "/x"}]}}]));
        let a = ok(admit(
            &view(&s),
            DestKind::Http,
            "x.example.net",
            443,
            Some(("GET", "/x")),
        ));
        assert!(matches!(
            filter_dial(&a, vec![sa("[::ffff:10.0.0.1]:443")]),
            Err(ScopeRefusal::PathNotAllowed(_))
        ));
        // a name target folds too
        let s = scope(json!([{"host": "a.example.com"}]));
        let a = ok(admit(&view(&s), DestKind::Http, "a.example.com", 443, None));
        let got = filter_dial(&a, vec![sa("[::ffff:10.0.0.1]:443")]).unwrap();
        assert_eq!(got.addrs(), [sa("10.0.0.1:443")]);
    }

    #[test]
    fn the_view_comes_from_tsc_alone() {
        let c = claims(None);
        assert!(matches!(ScopeView::of(&c), ScopeView::Unscoped));
        assert_eq!(ScopeView::of(&c).root_str(), "");
        let tsc = TaskScopeClaim {
            root: ROOT.into(),
            scope: scope(json!([{"host": "a.example.com"}])),
        };
        // whatever the typ says, a present tsc is a scope
        let mut c = claims(Some(tsc));
        for typ in ["broker", "broker-scoped", "anything"] {
            c.typ = typ.into();
            assert!(
                matches!(ScopeView::of(&c), ScopeView::Scoped { .. }),
                "{typ}"
            );
        }
        assert_eq!(ScopeView::of(&c).root_str(), ROOT);
        // an unparsable root never downgrades to Unscoped
        c.tsc.as_mut().unwrap().root = "nope".into();
        assert!(matches!(ScopeView::of(&c), ScopeView::Scoped { .. }));
        assert_eq!(ScopeView::of(&c).root_str(), Uuid::nil().to_string());
    }

    #[test]
    fn a_wrong_port_survivor_is_dropped() {
        let s = scope(json!([{"host": "a.example.com"}, {"cidr": "10.0.0.0/8"}]));
        let a = ok(admit(&view(&s), DestKind::Http, "a.example.com", 443, None));
        let got = filter_dial(&a, vec![sa("192.0.2.1:80"), sa("192.0.2.2:443")]).unwrap();
        assert_eq!(got.addrs(), [sa("192.0.2.2:443")]);
        let s = scope(json!([{"cidr": "10.0.0.0/8"}]));
        let a = ok(admit(&view(&s), DestKind::Http, "x.example.net", 443, None));
        assert!(matches!(
            filter_dial(&a, vec![sa("10.0.0.1:80")]),
            Err(ScopeRefusal::OutOfScope)
        ));
    }

    #[test]
    fn an_unscoped_admit_returns_survivors_untouched() {
        let a = admit(
            &ScopeView::Unscoped,
            DestKind::Http,
            "a.example.com",
            443,
            None,
        )
        .unwrap();
        let input = vec![sa("[::ffff:10.0.0.1]:80"), sa("192.0.2.1:9")];
        assert_eq!(filter_dial(&a, input.clone()).unwrap().into_addrs(), input);
    }

    #[test]
    fn a_denying_name_target_and_an_allowing_cidr_target() {
        let s = scope(json!([
            {"host": "a.example.com", "requests": {"deny": [{"methods": ["*"], "path": "/x"}]}},
            {"cidr": "10.0.0.0/8"}
        ]));
        let a = ok(admit(
            &view(&s),
            DestKind::Http,
            "a.example.com",
            443,
            Some(("GET", "/x")),
        ));
        assert!(!a.name_matched());
        assert_eq!(a.cidr().len(), 1);
        assert_eq!(a.rule_denied().map(|r| r.rule.as_str()), Some("deny:0"));
        let got = filter_dial(&a, vec![sa("10.0.0.1:443"), sa("192.0.2.1:443")]).unwrap();
        assert_eq!(got.addrs(), [sa("10.0.0.1:443")]);
        assert!(matches!(
            filter_dial(&a, vec![sa("192.0.2.1:443")]),
            Err(ScopeRefusal::OutOfScope)
        ));
    }

    #[test]
    fn connect_on_a_cidr_target_needs_connect_when_it_has_rules() {
        let rules = json!({"allow": [{"methods": ["GET"], "path": "/**"}]});
        let ip: IpAddr = "10.1.2.3".parse().unwrap();
        let s = scope(json!([{"cidr": "10.1.0.0/16", "requests": rules}]));
        assert!(matches!(
            admit_ip(&view(&s), DestKind::Connect, ip, 443, None),
            Err(ScopeRefusal::OutOfScope)
        ));
        assert!(matches!(
            admit(&view(&s), DestKind::Connect, "x.example.net", 443, None),
            Err(ScopeRefusal::OutOfScope)
        ));
        let s = scope(json!([{"cidr": "10.1.0.0/16", "requests": rules, "connect": true}]));
        assert!(admit_ip(&view(&s), DestKind::Connect, ip, 443, None).is_ok());
        assert!(admit(&view(&s), DestKind::Connect, "x.example.net", 443, None).is_ok());
    }

    #[test]
    fn ipv6_literals_through_admit() {
        let s = scope(json!([{"cidr": "2001:db8::/32"}, {"cidr": "10.0.0.0/8"}]));
        let v = view(&s);
        let a = ok(admit(&v, DestKind::Http, "[2001:db8::1]", 443, None));
        assert_eq!(a.host(), "2001:db8::1");
        assert!(admit(&v, DestKind::Http, "2001:db8::1", 443, None).is_err());
        assert!(admit(&v, DestKind::Http, "[2001:4860::1]", 443, None).is_err());
        let a = ok(admit(&v, DestKind::Http, "[::ffff:10.0.0.1]", 443, None));
        assert_eq!(a.host(), "10.0.0.1");
    }

    #[test]
    fn port_range_boundaries() {
        let s = scope(json!([{"host": "a.example.com", "ports": ["8000-8100"]}]));
        let v = view(&s);
        for (p, want) in [
            (7999, false),
            (8000, true),
            (8050, true),
            (8100, true),
            (8101, false),
        ] {
            assert_eq!(
                admit(&v, DestKind::Http, "a.example.com", p, None).is_ok(),
                want,
                "{p}"
            );
        }
    }

    // ---- the refusal funnel -------------------------------------------------------------------------------------

    use crate::decision::Route;
    use crate::egress_report::{Reason, Who};
    use crate::metrics::render_all;

    const SECRET_PATH: &str = "/bot123456:SECRET-TOKEN/sendMessage";
    const SECRET_QUERY: &str = "key=SECRET-QUERY-VALUE";

    /// Holds the shared refusal lock (the counters are process-global) so a delta is the test's alone.
    fn init_sinks() -> tokio::sync::MutexGuard<'static, ()> {
        let guard = crate::decision::REFUSAL_SERIAL.blocking_lock();
        let _ = crate::proxy::LOG_LINES.get_or_init(Default::default);
        if crate::egress_report::installed().is_none() {
            crate::egress_report::install(crate::egress_report::Reporter::new(1024, 256));
        }
        guard
    }

    fn lines_with(needle: &str) -> Vec<String> {
        crate::proxy::LOG_LINES
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.contains(needle))
            .cloned()
            .collect()
    }

    fn events_for(entry: &str) -> Vec<crate::egress_report::Event> {
        crate::egress_report::installed()
            .unwrap()
            .snapshot()
            .into_iter()
            .filter(|e| e.entry == entry)
            .collect()
    }

    /// The value of one `kubeclaw_broker_scope_refusals_total` series now.
    fn refusals(reason: &str, layer: &str) -> f64 {
        let series = format!(
            "kubeclaw_broker_scope_refusals_total{{reason=\"{reason}\",layer=\"{layer}\"}}"
        );
        render_all()
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{series} ")))
            .map_or(0.0, |v| v.parse().unwrap())
    }

    fn scoped_who() -> Who<'static> {
        let mut w = Who::named("user:alice");
        w.scope_root = ROOT;
        w
    }

    fn rule_ref(layer: Layer, rule: &str) -> ScopeRefusal {
        ScopeRefusal::PathNotAllowed(RuleRef {
            layer,
            rule: rule.into(),
        })
    }

    #[test]
    fn refuse_out_of_scope_writes_line_event_metric_and_the_scope_body() {
        let _serial = init_sinks();
        let before = refusals("out_of_scope", "scope");
        let d = refuse(
            scoped_who(),
            Route::Static,
            "ent-oos-static",
            "other.example.com:443",
            &ScopeRefusal::OutOfScope,
            Layer::Scope,
            "GET",
        );
        assert_eq!(d.status, axum::http::StatusCode::FORBIDDEN);
        assert_eq!(d.reason, Reason::OutOfScope);
        assert!(
            matches!(
                d.body,
                crate::decision::DenyBody::Text("destination outside the task target scope")
            ),
            "{:?}",
            d.body
        );
        let l = lines_with("entry=ent-oos-static ");
        assert_eq!(
            l,
            vec![format!("kubeclaw-broker: audit principal=user:alice workload=- entry=ent-oos-static dest=other.example.com:443 decision=denied reason=out_of_scope scope_root={ROOT}")]
        );
        let e = events_for("ent-oos-static");
        assert_eq!(
            (e.len(), e[0].reason, e[0].dest.as_str()),
            (1, "out_of_scope", "other.example.com:443")
        );
        assert_eq!(refusals("out_of_scope", "scope") - before, 1.0);
    }

    #[test]
    fn path_not_allowed_line_carries_layer_method_rule_and_never_a_path() {
        let _serial = init_sinks();
        let mut who = scoped_who();
        who.principal = "user:pna";
        for (rule, layer, entry) in [
            ("deny:2", Layer::Scope, "ent-pna-a"),
            ("allow-miss", Layer::Catalog, "ent-pna-b"),
            ("hygiene:encoded_separator", Layer::Scope, "ent-pna-c"),
        ] {
            let d = refuse(
                who,
                Route::Static,
                entry,
                "api.example.com:443",
                &rule_ref(layer, rule),
                layer,
                "GE T",
            );
            assert_eq!(d.reason, Reason::PathNotAllowed);
            let l = lines_with(&format!("entry={entry} "));
            let layer_word = if layer == Layer::Scope {
                "scope"
            } else {
                "catalog"
            };
            assert_eq!(
                l,
                vec![format!("kubeclaw-broker: audit principal=user:pna workload=- entry={entry} dest=api.example.com:443 decision=denied reason=path_not_allowed scope_root={ROOT} layer={layer_word} method=GE\\ T rule={rule}")]
            );
        }
        assert!(matches!(
            refuse(
                who,
                Route::Static,
                "ent-pna-d",
                "a.example.com:443",
                &rule_ref(Layer::Catalog, "deny:0"),
                Layer::Catalog,
                "GET"
            )
            .body,
            crate::decision::DenyBody::Text("request not allowed by entry policy")
        ));
        assert!(matches!(
            refuse(
                who,
                Route::Static,
                "ent-pna-e",
                "a.example.com:443",
                &rule_ref(Layer::Scope, "deny:0"),
                Layer::Scope,
                "GET"
            )
            .body,
            crate::decision::DenyBody::Text("request not allowed by the task target scope")
        ));
    }

    #[test]
    fn refusal_audit_lines_never_carry_a_path() {
        let _serial = init_sinks();
        let who = scoped_who();
        // A path and a query are never a parameter of `refuse`; the one request-influenced field is the method.
        let routes = [
            (Route::Static, "ent-nopath-static"),
            (Route::Public, "ent-nopath-public"),
            (Route::Dynamic, "svc:7d0b6a52-5f0e-4f6c-9d57-0a1f6d3c2b22"),
            (Route::Tunnel, "ent-nopath-tunnel"),
            (Route::PublicConnect, "ent-nopath-pc"),
            (Route::WebSocket, "ent-nopath-ws"),
        ];
        for (route, entry) in routes {
            let _ = refuse(
                who,
                route,
                entry,
                "api.example.com:443",
                &rule_ref(Layer::Scope, "deny:1"),
                Layer::Scope,
                "POST",
            );
            let _ = refuse(
                who,
                route,
                entry,
                "api.example.com:443",
                &ScopeRefusal::OutOfScope,
                Layer::Scope,
                "POST",
            );
        }
        let mut all = lines_with("scope_root=").join("\n");
        for entry in [
            "ent-nopath-static",
            "ent-nopath-public",
            "ent-nopath-tunnel",
            "ent-nopath-pc",
            "ent-nopath-ws",
        ] {
            for e in events_for(entry) {
                all.push_str(&serde_json::to_string(&e).unwrap());
            }
        }
        all.push_str(&render_all());
        for needle in [SECRET_PATH, "SECRET-TOKEN", SECRET_QUERY, "sendMessage"] {
            assert!(!all.contains(needle), "{needle} leaked: {all}");
        }
    }

    #[test]
    fn every_route_writes_its_own_formatter_with_the_scope_root() {
        let _serial = init_sinks();
        let who = scoped_who();
        let oos = ScopeRefusal::OutOfScope;
        let _ = refuse(
            who,
            Route::Public,
            "ent-rt-public",
            "api.example.com:8443",
            &oos,
            Layer::Scope,
            "GET",
        );
        assert_eq!(
            lines_with("entry=ent-rt-public "),
            vec![format!("kubeclaw-broker: audit principal=user:alice workload=- entry=ent-rt-public kind=public host=api.example.com port=8443 decision=denied status=- reason=out_of_scope scope_root={ROOT}")]
        );
        let svc = "7d0b6a52-5f0e-4f6c-9d57-0a1f6d3c2b33";
        let _ = refuse(
            who,
            Route::Dynamic,
            &format!("svc:{svc}"),
            "svc.example.org:443",
            &oos,
            Layer::Scope,
            "GET",
        );
        assert_eq!(
            lines_with(&format!("entry=svc:{svc} ")),
            vec![format!("kubeclaw-broker: audit principal=user:alice workload=- pri=- entry=svc:{svc} owner=- dest=svc.example.org:443 decision=denied reason=out_of_scope scope_root={ROOT}")]
        );
        let d = refuse(
            who,
            Route::PublicConnect,
            "ent-rt-pc",
            "api.example.com:443",
            &oos,
            Layer::Scope,
            "CONNECT",
        );
        assert!(
            matches!(d.body, crate::decision::DenyBody::Empty),
            "a CONNECT refusal keeps its empty body"
        );
        assert_eq!(d.reason, Reason::OutOfScope);
        assert_eq!(
            lines_with("entry=ent-rt-pc "),
            vec![format!("kubeclaw-broker: tunnel_audit event=connect kind=public principal=user:alice workload=- entry=ent-rt-pc host=api.example.com:443 dest=- decision=denied reason=out_of_scope scope_root={ROOT}")]
        );
        let d = refuse(
            who,
            Route::Tunnel,
            "ent-rt-tunnel",
            "10.0.0.1:22",
            &oos,
            Layer::Scope,
            "CONNECT",
        );
        assert!(matches!(d.body, crate::decision::DenyBody::Empty));
        assert_eq!(
            lines_with("entry=ent-rt-tunnel "),
            vec![format!("kubeclaw-broker: tunnel_audit event=connect principal=user:alice workload=- entry=ent-rt-tunnel dest=10.0.0.1:22 decision=denied reason=out_of_scope scope_root={ROOT}")]
        );
        let d = refuse(
            who,
            Route::WebSocket,
            "ent-rt-ws",
            "api.example.com:443",
            &oos,
            Layer::Scope,
            "GET",
        );
        assert!(matches!(
            d.body,
            crate::decision::DenyBody::Text("destination outside the task target scope")
        ));
        assert_eq!(
            lines_with("entry=ent-rt-ws "),
            vec![format!("kubeclaw-broker: tunnel_audit event=ws principal=user:alice workload=- entry=ent-rt-ws dest=api.example.com:443 decision=denied reason=out_of_scope scope_root={ROOT}")]
        );
    }

    #[test]
    fn scope_refusals_are_counted_by_layer_and_reason() {
        let _serial = init_sinks();
        let keys = [
            ("out_of_scope", "scope"),
            ("path_not_allowed", "scope"),
            ("path_not_allowed", "catalog"),
        ];
        let before: Vec<f64> = keys.iter().map(|(r, l)| refusals(r, l)).collect();
        let who = scoped_who();
        let _ = refuse(
            who,
            Route::Static,
            "ent-cnt",
            "a.example.com:443",
            &ScopeRefusal::OutOfScope,
            Layer::Scope,
            "GET",
        );
        let _ = refuse(
            who,
            Route::Static,
            "ent-cnt",
            "a.example.com:443",
            &rule_ref(Layer::Catalog, "allow-miss"),
            Layer::Catalog,
            "GET",
        );
        let _ = refuse(
            who,
            Route::Static,
            "ent-cnt",
            "a.example.com:443",
            &rule_ref(Layer::Scope, "deny:0"),
            Layer::Scope,
            "GET",
        );
        let _ = refuse(
            who,
            Route::Static,
            "ent-cnt",
            "a.example.com:443",
            &rule_ref(Layer::Scope, "deny:0"),
            Layer::Scope,
            "GET",
        );
        let after: Vec<f64> = keys.iter().map(|(r, l)| refusals(r, l)).collect();
        let delta: Vec<f64> = after.iter().zip(&before).map(|(a, b)| a - b).collect();
        assert_eq!(delta, [1.0, 2.0, 1.0]);
    }
}
