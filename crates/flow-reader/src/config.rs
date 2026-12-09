//! The binary's environment.
//!
//! | variable | meaning |
//! |----------|---------|
//! | `KUBECLAW_NAMESPACE` | required: the namespace whose pods' drops are reported |
//! | `KUBECLAW_EGRESS_REPORT_URL` | required: the coordinator's `POST /v1/egress-events` URL (gateway listener, 9003) |
//! | `KUBECLAW_FLOW_READER_TOKEN_PATH` | required: the projected ServiceAccount token the POST authenticates with |
//! | `KUBECLAW_FLOW_READER_EXIT_AFTER_SECS` | read by `main`: exit non-zero after this long without a successful dial (default 60) |
//! | `HUBBLE_SOCKET` | the agent's Hubble socket (default `/var/run/cilium/hubble.sock`) |
//! | `NODE_NAME` | this node's name (logging only) |
//! | `KUBECLAW_FLOW_READER_METRICS_BIND` | optional `ip:port` for `GET /metrics` (unset or empty: no listener) |

use std::net::SocketAddr;
use std::path::PathBuf;

pub const DEFAULT_SOCKET: &str = "/var/run/cilium/hubble.sock";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub namespace: String,
    pub report_url: String,
    pub token_path: PathBuf,
    pub socket: PathBuf,
    pub node_name: String,
    pub metrics_bind: Option<SocketAddr>,
}

impl Config {
    /// Reads the configuration through `get` (the process environment in production).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> anyhow::Result<Config> {
        let opt = |k: &str| get(k).filter(|v| !v.trim().is_empty());
        let req = |k: &str| opt(k).ok_or_else(|| anyhow::anyhow!("{k} is required"));
        let metrics_bind = opt("KUBECLAW_FLOW_READER_METRICS_BIND")
            .map(|v| {
                v.parse::<SocketAddr>().map_err(|e| {
                    anyhow::anyhow!(
                        "KUBECLAW_FLOW_READER_METRICS_BIND must be a socket address: {e}"
                    )
                })
            })
            .transpose()?;
        Ok(Config {
            namespace: req("KUBECLAW_NAMESPACE")?,
            report_url: req("KUBECLAW_EGRESS_REPORT_URL")?,
            token_path: req("KUBECLAW_FLOW_READER_TOKEN_PATH")?.into(),
            socket: opt("HUBBLE_SOCKET")
                .unwrap_or_else(|| DEFAULT_SOCKET.into())
                .into(),
            node_name: opt("NODE_NAME").unwrap_or_else(|| "unknown".into()),
            metrics_bind,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cfg(pairs: &[(&str, &str)]) -> anyhow::Result<Config> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::from_lookup(|k| m.get(k).cloned())
    }

    #[test]
    fn required_and_default_values() {
        let base = [
            ("KUBECLAW_NAMESPACE", "kubeclaw"),
            (
                "KUBECLAW_EGRESS_REPORT_URL",
                "http://c:9003/v1/egress-events",
            ),
            ("KUBECLAW_FLOW_READER_TOKEN_PATH", "/t"),
        ];
        let c = cfg(&base).unwrap();
        assert_eq!(c.socket, PathBuf::from(DEFAULT_SOCKET));
        assert_eq!(c.metrics_bind, None);
        assert_eq!(c.node_name, "unknown");
        for skip in 0..3 {
            let partial: Vec<_> = base
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != skip)
                .map(|(_, p)| *p)
                .collect();
            let e = cfg(&partial).unwrap_err().to_string();
            assert!(e.contains(base[skip].0) && e.contains("required"), "{e}");
        }
        let mut with = base.to_vec();
        with.extend([
            ("HUBBLE_SOCKET", "/x.sock"),
            ("NODE_NAME", "n1"),
            ("KUBECLAW_FLOW_READER_METRICS_BIND", "0.0.0.0:9090"),
        ]);
        let c = cfg(&with).unwrap();
        assert_eq!(
            (c.socket, c.node_name.as_str()),
            (PathBuf::from("/x.sock"), "n1")
        );
        assert_eq!(c.metrics_bind, Some("0.0.0.0:9090".parse().unwrap()));
        with.push(("KUBECLAW_FLOW_READER_METRICS_BIND", "nonsense"));
        assert!(cfg(&with)
            .unwrap_err()
            .to_string()
            .contains("KUBECLAW_FLOW_READER_METRICS_BIND"));
    }
}
