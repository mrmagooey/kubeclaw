//! Which Envoy cluster an Allow dials. The Rust plane has no clusters; the name is what the ext_authz adapter sends in
//! `x-kubeclaw-cluster` and what the static Envoy config's routes select on.

use super::{Allow, Scheme, TimeoutClass};

/// The six upstream clusters of the static Envoy config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cluster {
    Plain,
    PlainPublic,
    Tls,
    TlsPublic,
    Tcp,
    TcpPublic,
}

impl Cluster {
    /// The cluster's name in the Envoy config.
    pub fn as_str(self) -> &'static str {
        match self {
            Cluster::Plain => "plain",
            Cluster::PlainPublic => "plain_public",
            Cluster::Tls => "tls",
            Cluster::TlsPublic => "tls_public",
            Cluster::Tcp => "tcp",
            Cluster::TcpPublic => "tcp_public",
        }
    }

    /// The cluster a verdict's `(scheme, timeout class)` selects.
    pub fn of(allow: &Allow) -> Cluster {
        match (allow.scheme, allow.timeout) {
            (Scheme::Plain, TimeoutClass::None) => Cluster::Plain,
            (Scheme::Plain, TimeoutClass::Public) => Cluster::PlainPublic,
            (Scheme::Tls, TimeoutClass::None) => Cluster::Tls,
            (Scheme::Tls, TimeoutClass::Public) => Cluster::TlsPublic,
            (Scheme::Tcp, TimeoutClass::None) => Cluster::Tcp,
            (Scheme::Tcp, TimeoutClass::Public) => Cluster::TcpPublic,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decision::verdict::sample_allow;

    #[test]
    fn the_six_pairs_map_to_the_six_names() {
        let table = [
            (Scheme::Plain, TimeoutClass::None, Cluster::Plain, "plain"),
            (
                Scheme::Plain,
                TimeoutClass::Public,
                Cluster::PlainPublic,
                "plain_public",
            ),
            (Scheme::Tls, TimeoutClass::None, Cluster::Tls, "tls"),
            (
                Scheme::Tls,
                TimeoutClass::Public,
                Cluster::TlsPublic,
                "tls_public",
            ),
            (Scheme::Tcp, TimeoutClass::None, Cluster::Tcp, "tcp"),
            (
                Scheme::Tcp,
                TimeoutClass::Public,
                Cluster::TcpPublic,
                "tcp_public",
            ),
        ];
        for (scheme, timeout, cluster, name) in table {
            let allow = Allow {
                scheme,
                timeout,
                ..sample_allow()
            };
            assert_eq!(Cluster::of(&allow), cluster);
            assert_eq!(cluster.as_str(), name);
        }
    }
}
