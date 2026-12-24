//! The address policies behind one function: resolve a name (through the injectable resolver) and filter the answer.
//! The static, public and dynamic HTTP policies exist so far; the others are added with their modes.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use super::scope::{filter_dial, Admit, ScopeRefusal};
use super::DecisionCtx;
use crate::connect::Resolver;

/// What a policy that does not use the static resolver reads: the lookup, internal ranges and API server the egress
/// object was built with (`PublicEgress::address_inputs`).
pub(crate) struct AddressInputs<'a> {
    pub lookup: &'a Arc<dyn Resolver>,
    pub internal_ranges: &'a [ipnet::Ipv4Net],
    pub api_server: Option<Ipv4Addr>,
}

/// Which policy applies to the name being dialled.
// The CONNECT and WebSocket policies (later tasks) are not `*Http`; the suffix names the request shape.
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AddressPolicy<'a> {
    /// A static Host or Range entry: the internal-range deny-list, IPv4 only, `.svc.cluster.local` exempt from the
    /// IPv4 deny-list but never from the IPv6 refusal.
    StaticHttp,
    /// A public entry's request: the entry's own lookup, IPv4 only, the internal-range deny-list and the private/shared
    /// space (re-allowed only by the entry's `allow_private_cidrs`). Never moves `dns_denied`.
    PublicHttp { allow_private: &'a [ipnet::Ipv4Net] },
    /// A dynamic service's request: the dynamic egress's lookup, IPv4 only, the same filter as the public policy with
    /// the service policy's `allow_private_cidrs`. Never moves `dns_denied`.
    DynamicHttp { allow_private: &'a [ipnet::Ipv4Net] },
    /// A tunnel entry's CONNECT: the static resolver, IPv4 only, the internal-range deny-list unless `exempt`, and
    /// any denied or non-IPv4 address fails the whole answer. Exactly one address comes back.
    Tunnel { exempt: bool },
}

/// What narrows the resolved list after the policy's own filter: nothing, or the task target scope's address phase.
#[derive(Debug, Clone, Copy)]
pub(crate) enum DialFilter<'a> {
    None,
    Scope(&'a Admit<'a>),
}

/// Why no address came back.
#[derive(Debug)]
pub(crate) enum AddrRefusal {
    /// The name lookup itself failed.
    Resolution(io::Error),
    /// Every address was refused; `not_ipv4` when the whole non-empty answer was IPv6. `addr` is the address that
    /// failed the whole attempt, for the policy that fails on the first one (tunnel); `None` for the filtering ones.
    Denied {
        not_ipv4: bool,
        addr: Option<SocketAddr>,
    },
    /// The resolved list left nothing inside the task target scope (or inside a CIDR target whose rules allow).
    Scope(ScopeRefusal),
}

/// The addresses to dial for `host:port`, in answer order, each carrying `port`, narrowed by `filter` on the RESOLVED,
/// pinned list: with a scope filter the list that comes back is exactly the `DialList` and nothing else may be dialled.
pub(crate) async fn check(
    ctx: &DecisionCtx<'_>,
    policy: AddressPolicy<'_>,
    host: &str,
    port: u16,
    filter: &DialFilter<'_>,
) -> Result<Vec<SocketAddr>, AddrRefusal> {
    let survivors = policy_addrs(ctx, policy, host, port).await?;
    narrow(filter, survivors)
}

/// Applies `filter` to a resolved list: with a scope filter the list that comes back is exactly the `DialList`.
fn narrow(
    filter: &DialFilter<'_>,
    survivors: Vec<SocketAddr>,
) -> Result<Vec<SocketAddr>, AddrRefusal> {
    match filter {
        DialFilter::None => Ok(survivors),
        DialFilter::Scope(admit) => {
            let list = filter_dial(admit, survivors).map_err(AddrRefusal::Scope)?;
            // Nothing to dial is a refusal, never an empty pinned list.
            if list.addrs().is_empty() {
                return Err(AddrRefusal::Scope(ScopeRefusal::OutOfScope));
            }
            Ok(list.into_addrs())
        }
    }
}

async fn policy_addrs(
    ctx: &DecisionCtx<'_>,
    policy: AddressPolicy<'_>,
    host: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, AddrRefusal> {
    match policy {
        AddressPolicy::StaticHttp => static_http(ctx, host, port).await,
        AddressPolicy::PublicHttp { allow_private } => {
            let Some(public) = ctx.0.public.as_ref() else {
                return Err(AddrRefusal::Resolution(io::Error::new(
                    io::ErrorKind::NotFound,
                    "no public egress",
                )));
            };
            resolve_filtered(public.address_inputs(), allow_private, host, port).await
        }
        AddressPolicy::DynamicHttp { allow_private } => {
            let Some(dynamic) = ctx.0.dynamic.as_ref() else {
                return Err(AddrRefusal::Resolution(io::Error::new(
                    io::ErrorKind::NotFound,
                    "no dynamic egress",
                )));
            };
            resolve_filtered(dynamic.address_inputs(), allow_private, host, port).await
        }
        AddressPolicy::Tunnel { exempt } => tunnel(ctx, host, port, exempt).await,
    }
}

/// Resolves `host` through `inputs.lookup` and keeps the addresses the dynamic and public deny-list admits (plus
/// `allow_private`), in answer order, each carrying `port`.
pub(crate) async fn resolve_filtered(
    inputs: AddressInputs<'_>,
    allow_private: &[ipnet::Ipv4Net],
    host: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, AddrRefusal> {
    let answer = inputs
        .lookup
        .lookup(host, port)
        .await
        .map_err(AddrRefusal::Resolution)?;
    let not_ipv4 = crate::dns_filter::all_ipv6(&answer);
    let (survivors, discarded) = crate::dynamic::filter_dynamic_addrs(
        answer,
        inputs.internal_ranges,
        inputs.api_server,
        allow_private,
    );
    if discarded > 0 {
        crate::dynamic::log_line(format!(
            "kubeclaw-broker: WARN dynamic dns host={} discarded_denied_addresses={discarded}",
            crate::proxy::escape_for_audit_line(host)
        ));
    }
    if survivors.is_empty() {
        return Err(AddrRefusal::Denied {
            not_ipv4,
            addr: None,
        });
    }
    Ok(survivors
        .into_iter()
        .map(|a| SocketAddr::new(a.ip(), port))
        .collect())
}

async fn static_http(
    ctx: &DecisionCtx<'_>,
    host: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, AddrRefusal> {
    // A literal is dialled as is: a Host literal was refused (or not) by `literal_host_denied` before the secret was
    // read, a Range address is inside its validated CIDR.
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let answer = ctx
        .0
        .resolver
        .lookup(host, port)
        .await
        .map_err(AddrRefusal::Resolution)?;
    let not_ipv4 = crate::dns_filter::all_ipv6(&answer);
    let exempt = crate::dns_filter::is_cluster_local_exempt(host);
    let survivors =
        crate::dns_filter::filter_addrs(answer, exempt, &ctx.0.internal_ranges, ctx.0.api_server);
    if survivors.is_empty() {
        return Err(AddrRefusal::Denied {
            not_ipv4,
            addr: None,
        });
    }
    Ok(survivors
        .into_iter()
        .map(|a| SocketAddr::new(a.ip(), port))
        .collect())
}

/// The tunnel policy (`connect::resolve_and_check`): one pinned address, any denied or non-IPv4 address in the
/// answer fails the whole attempt and names that address.
async fn tunnel(
    ctx: &DecisionCtx<'_>,
    host: &str,
    port: u16,
    exempt: bool,
) -> Result<Vec<SocketAddr>, AddrRefusal> {
    use crate::connect::{resolve_and_check, CheckError};
    match resolve_and_check(
        ctx.0.resolver.as_ref(),
        host,
        port,
        &ctx.0.internal_ranges,
        ctx.0.api_server,
        exempt,
    )
    .await
    {
        Ok(addr) => Ok(vec![addr]),
        Err(CheckError::Resolution(detail)) => {
            Err(AddrRefusal::Resolution(io::Error::other(detail)))
        }
        Err(CheckError::Denied { addr }) => Err(AddrRefusal::Denied {
            not_ipv4: false,
            addr: Some(addr),
        }),
        Err(CheckError::NotIpv4 { addr }) => Err(AddrRefusal::Denied {
            not_ipv4: true,
            addr: Some(addr),
        }),
    }
}

/// The public/tcp CONNECT policy (variant 4): ONE answer set (a strict IPv4 literal as a one-element list with no
/// lookup, a name through one lookup of the static resolver), filtered per candidate with that candidate's own allow
/// list; the first candidate with a surviving address wins and its first survivor is the one pinned dial address.
/// `Denied.addr` is always `None` (the audit `dest` of a refusal is `-`).
pub(crate) async fn check_connect<'a>(
    ctx: &DecisionCtx<'_>,
    candidates: &[&'a crate::catalog::CatalogEntry],
    literal: Option<Ipv4Addr>,
    host: &str,
    port: u16,
    filter: &DialFilter<'_>,
) -> Result<(&'a crate::catalog::CatalogEntry, SocketAddr), AddrRefusal> {
    let addrs = match literal {
        Some(ip) => vec![SocketAddr::new(IpAddr::V4(ip), port)],
        None => match ctx.0.resolver.lookup(host, port).await {
            Ok(a) if !a.is_empty() => a,
            Ok(_) => return Err(empty_answer()),
            Err(e) => {
                eprintln!("kubeclaw-broker: connect lookup for '{host}' failed: {e}");
                return Err(AddrRefusal::Resolution(e));
            }
        },
    };
    // The scope narrows the answer BEFORE the pick, so the picked address is always inside it; the pick itself is
    // unchanged and only sees a shorter list.
    let addrs = narrow(filter, addrs)?;
    crate::public::pick_connect_dial(&addrs, candidates, &ctx.0.internal_ranges, ctx.0.api_server)
        .map_err(|e| AddrRefusal::Denied {
            not_ipv4: e == crate::public::PickError::NotIpv4,
            addr: None,
        })
}

fn empty_answer() -> AddrRefusal {
    AddrRefusal::Resolution(io::Error::new(io::ErrorKind::NotFound, "empty answer"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decision::scope::{admit, DestKind, ScopeView};
    use crate::decision::testkit;
    use crate::scope::TargetScope;
    use crate::secrets::{SecretError, SecretLocator, SecretStore, StoredSecret};
    use crate::token::KeyRing;
    use serde_json::json;

    struct Fixed(Vec<IpAddr>);

    #[async_trait::async_trait]
    impl Resolver for Fixed {
        async fn lookup(&self, _host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
            // A bare lookup answer carries the port it was asked for.
            Ok(self.0.iter().map(|ip| SocketAddr::new(*ip, port)).collect())
        }
    }

    struct NoStore;

    #[async_trait::async_trait]
    impl SecretStore for NoStore {
        async fn get(&self, _r: &SecretLocator) -> Result<StoredSecret, SecretError> {
            Err(SecretError::Denied)
        }
        async fn put(&self, _r: &SecretLocator, _v: &StoredSecret) -> Result<u64, SecretError> {
            Err(SecretError::Denied)
        }
        async fn delete(&self, _r: &SecretLocator) -> Result<(), SecretError> {
            Err(SecretError::Denied)
        }
    }

    fn state(ips: &[&str]) -> Arc<crate::proxy::AppState> {
        testkit::state(
            vec![],
            KeyRing::generate("k1"),
            Arc::new(Fixed(ips.iter().map(|i| i.parse().unwrap()).collect())),
            Arc::new(NoStore),
        )
    }

    fn scope(targets: serde_json::Value) -> TargetScope {
        TargetScope::parse(&json!({ "targets": targets })).unwrap()
    }

    async fn run(
        ips: &[&str],
        targets: serde_json::Value,
        host: &str,
        port: u16,
    ) -> Result<Vec<SocketAddr>, AddrRefusal> {
        let st = state(ips);
        let ctx = DecisionCtx::new(&st);
        let s = scope(targets);
        let view = ScopeView::Scoped {
            root: uuid::Uuid::nil(),
            scope: &s,
        };
        let a = admit(&view, DestKind::Http, host, port, Some(("GET", "/"))).unwrap();
        check(
            &ctx,
            AddressPolicy::StaticHttp,
            a.host(),
            a.port(),
            &DialFilter::Scope(&a),
        )
        .await
    }

    #[tokio::test]
    async fn a_scope_filter_keeps_only_the_addresses_inside_the_cidr_and_their_port() {
        let got = run(
            &["93.184.216.34", "8.8.8.8"],
            json!([{"cidr": "93.184.216.0/24"}]),
            "api.test",
            443,
        )
        .await
        .unwrap();
        assert_eq!(
            got,
            vec!["93.184.216.34:443".parse::<SocketAddr>().unwrap()]
        );
    }

    #[tokio::test]
    async fn a_name_target_leaves_the_policys_survivors_untouched() {
        let got = run(
            &["93.184.216.34", "8.8.8.8"],
            json!([{"host": "api.test"}]),
            "api.test",
            443,
        )
        .await
        .unwrap();
        assert_eq!(got.len(), 2);
        assert!(got.iter().all(|a| a.port() == 443));
    }

    #[tokio::test]
    async fn an_empty_scope_filtered_list_is_a_scope_refusal_never_an_empty_dial() {
        let err = run(
            &["8.8.8.8"],
            json!([{"cidr": "93.184.216.0/24"}]),
            "api.test",
            443,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AddrRefusal::Scope(ScopeRefusal::OutOfScope)));
    }

    #[tokio::test]
    async fn no_filter_changes_nothing() {
        let st = state(&["93.184.216.34", "8.8.8.8"]);
        let ctx = DecisionCtx::new(&st);
        let got = check(
            &ctx,
            AddressPolicy::StaticHttp,
            "api.test",
            443,
            &DialFilter::None,
        )
        .await
        .unwrap();
        assert_eq!(got.len(), 2);
    }
}
