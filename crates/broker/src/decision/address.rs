//! The address policies behind one function: resolve a name (through the injectable resolver) and filter the answer.
//! Only the static HTTP policy exists so far; the others are added with their modes.

use std::io;
use std::net::{IpAddr, SocketAddr};

use super::DecisionCtx;

/// Which policy applies to the name being dialled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AddressPolicy {
    /// A static Host or Range entry: the internal-range deny-list, IPv4 only, `.svc.cluster.local` exempt from the
    /// IPv4 deny-list but never from the IPv6 refusal.
    StaticHttp,
}

/// Why no address came back.
#[derive(Debug)]
pub(crate) enum AddrRefusal {
    /// The name lookup itself failed.
    Resolution(io::Error),
    /// Every address was refused; `not_ipv4` when the whole non-empty answer was IPv6.
    Denied { not_ipv4: bool },
}

/// The addresses to dial for `host:port`, in answer order, each carrying `port`.
pub(crate) async fn check(
    ctx: &DecisionCtx<'_>,
    policy: AddressPolicy,
    host: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, AddrRefusal> {
    match policy {
        AddressPolicy::StaticHttp => static_http(ctx, host, port).await,
    }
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
        return Err(AddrRefusal::Denied { not_ipv4 });
    }
    Ok(survivors
        .into_iter()
        .map(|a| SocketAddr::new(a.ip(), port))
        .collect())
}
