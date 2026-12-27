//! Data-plane selection and the Envoy-mode bind addresses (spec 5.9, D24).
//!
//! `KUBECLAW_BROKER_DATA_PLANE` is `rust` (default) or `envoy`; anything else is a startup error. In Envoy mode the
//! authz/access-log service and the control router are loopback-only: they serve credentials decisions and `/verify`,
//! which must not be reachable without Envoy in front.

use std::net::SocketAddr;

/// Which data plane the broker runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataPlane {
    Rust,
    Envoy,
}

impl DataPlane {
    /// `None`, the empty string and `rust` select the Rust plane, `envoy` the Envoy plane, anything else is an error naming the variable.
    pub fn parse(raw: Option<&str>) -> anyhow::Result<DataPlane> {
        match raw {
            None | Some("") | Some("rust") => Ok(DataPlane::Rust),
            Some("envoy") => Ok(DataPlane::Envoy),
            Some(other) => anyhow::bail!(
                "KUBECLAW_BROKER_DATA_PLANE is '{other}'; it must be 'rust' (default) or 'envoy'"
            ),
        }
    }
}

pub const DEFAULT_AUTHZ_BIND: &str = "127.0.0.1:18081";
pub const DEFAULT_ROUTER_BIND: &str = "127.0.0.1:18443";
pub const DEFAULT_HEALTH_BIND: &str = "0.0.0.0:9008";

/// The three Envoy-mode listeners (the Rust plane's 8443 is not bound).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EnvoyBinds {
    /// ext_authz, access-log and `grpc.health.v1` (gRPC).
    pub authz: SocketAddr,
    /// The control router (`/keys`, `/keys.jwks`, `/healthz`, `/verify/:id`).
    pub router: SocketAddr,
    /// The health-only listener (`GET /healthz`); reachable by the kubelet, so any address is allowed.
    pub health: SocketAddr,
}

fn parse_bind(name: &str, raw: &str, loopback_only: bool) -> anyhow::Result<SocketAddr> {
    let addr: SocketAddr = raw
        .parse()
        .map_err(|e| anyhow::anyhow!("{name} '{raw}' is not a socket address: {e}"))?;
    if loopback_only && !addr.ip().is_loopback() {
        anyhow::bail!(
            "{name} '{raw}' is not a loopback address; the Envoy data plane serves it on loopback only"
        );
    }
    Ok(addr)
}

impl EnvoyBinds {
    /// Reads the bind variables through `get` (unset or empty selects the default). The authz and router binds must
    /// be loopback.
    pub fn from_lookup(
        get: &dyn Fn(&str) -> anyhow::Result<Option<String>>,
    ) -> anyhow::Result<EnvoyBinds> {
        let one = |name: &str, default: &str, loopback: bool| -> anyhow::Result<SocketAddr> {
            let raw = get(name)?.filter(|v| !v.is_empty());
            parse_bind(name, raw.as_deref().unwrap_or(default), loopback)
        };
        Ok(EnvoyBinds {
            authz: one("KUBECLAW_BROKER_AUTHZ_BIND", DEFAULT_AUTHZ_BIND, true)?,
            router: one("KUBECLAW_BROKER_ROUTER_BIND", DEFAULT_ROUTER_BIND, true)?,
            health: one("KUBECLAW_BROKER_HEALTH_BIND", DEFAULT_HEALTH_BIND, false)?,
        })
    }
}

/// The health listener's bind from `KUBECLAW_BROKER_HEALTH_BIND` (unset or empty selects `0.0.0.0:9008`), for both data
/// planes. An unparsable value is an error naming the variable.
pub fn health_bind_from(
    get: &dyn Fn(&str) -> anyhow::Result<Option<String>>,
) -> anyhow::Result<SocketAddr> {
    let raw = get("KUBECLAW_BROKER_HEALTH_BIND")?.filter(|v| !v.is_empty());
    parse_bind(
        "KUBECLAW_BROKER_HEALTH_BIND",
        raw.as_deref().unwrap_or(DEFAULT_HEALTH_BIND),
        false,
    )
}

/// [`health_bind_from`] over the process environment.
pub fn health_bind_from_env() -> anyhow::Result<SocketAddr> {
    health_bind_from(&env_lookup)
}

fn env_lookup(name: &str) -> anyhow::Result<Option<String>> {
    match std::env::var(name) {
        Ok(v) => Ok(Some(v)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            anyhow::bail!("{name} is set but is not valid UTF-8")
        }
    }
}

/// Resolves the data plane from `get`: `None` for the Rust plane, the binds for the Envoy plane.
pub fn resolve(
    get: &dyn Fn(&str) -> anyhow::Result<Option<String>>,
) -> anyhow::Result<Option<EnvoyBinds>> {
    match DataPlane::parse(get("KUBECLAW_BROKER_DATA_PLANE")?.as_deref())? {
        DataPlane::Rust => Ok(None),
        DataPlane::Envoy => EnvoyBinds::from_lookup(get).map(Some),
    }
}

/// [`resolve`] over the process environment. A value that is not valid UTF-8 is an error, never "unset".
pub fn from_env() -> anyhow::Result<Option<EnvoyBinds>> {
    resolve(&env_lookup)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> anyhow::Result<Option<String>> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| Ok(m.get(k).cloned())
    }

    #[test]
    fn unset_and_rust_select_the_rust_plane() {
        assert_eq!(DataPlane::parse(None).unwrap(), DataPlane::Rust);
        assert_eq!(DataPlane::parse(Some("rust")).unwrap(), DataPlane::Rust);
        assert_eq!(DataPlane::parse(Some("envoy")).unwrap(), DataPlane::Envoy);
        assert_eq!(DataPlane::parse(Some("")).unwrap(), DataPlane::Rust);
        assert!(resolve(&lookup(&[("KUBECLAW_BROKER_DATA_PLANE", "")]))
            .unwrap()
            .is_none());
        assert!(resolve(&lookup(&[])).unwrap().is_none());
        assert!(resolve(&lookup(&[("KUBECLAW_BROKER_DATA_PLANE", "rust")]))
            .unwrap()
            .is_none());
    }

    #[test]
    fn anything_else_is_an_error_naming_the_variable() {
        for bad in ["bogus", " ", "Envoy", "envoy "] {
            let e = DataPlane::parse(Some(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_BROKER_DATA_PLANE"), "{e}");
        }
    }

    #[test]
    fn envoy_mode_defaults() {
        let b = resolve(&lookup(&[("KUBECLAW_BROKER_DATA_PLANE", "envoy")]))
            .unwrap()
            .unwrap();
        assert_eq!(b.authz, "127.0.0.1:18081".parse().unwrap());
        assert_eq!(b.router, "127.0.0.1:18443".parse().unwrap());
        assert_eq!(b.health, "0.0.0.0:9008".parse().unwrap());
    }

    #[test]
    fn the_binds_are_not_read_in_rust_mode() {
        // A bad bind in the Rust plane's environment is not this module's business.
        let got = resolve(&lookup(&[("KUBECLAW_BROKER_AUTHZ_BIND", "0.0.0.0:1")])).unwrap();
        assert!(got.is_none());
    }

    #[test]
    fn a_non_loopback_authz_or_router_bind_is_refused() {
        for var in ["KUBECLAW_BROKER_AUTHZ_BIND", "KUBECLAW_BROKER_ROUTER_BIND"] {
            for bad in ["0.0.0.0:18081", "10.1.2.3:18081", "[::]:18081"] {
                let e = resolve(&lookup(&[
                    ("KUBECLAW_BROKER_DATA_PLANE", "envoy"),
                    (var, bad),
                ]))
                .unwrap_err()
                .to_string();
                assert!(e.contains("loopback") && e.contains(var), "{e}");
            }
            let ok = resolve(&lookup(&[
                ("KUBECLAW_BROKER_DATA_PLANE", "envoy"),
                (var, "[::1]:19000"),
            ]));
            assert!(ok.is_ok());
        }
    }

    #[test]
    fn the_rust_plane_health_bind_defaults_and_names_the_variable_on_error() {
        let none = lookup(&[]);
        assert_eq!(
            health_bind_from(&none).unwrap(),
            "0.0.0.0:9008".parse().unwrap()
        );
        let bad = lookup(&[("KUBECLAW_BROKER_HEALTH_BIND", "nonsense")]);
        let e = health_bind_from(&bad).unwrap_err().to_string();
        assert!(e.contains("KUBECLAW_BROKER_HEALTH_BIND"), "{e}");
    }

    #[test]
    fn the_health_bind_may_be_any_address_and_must_parse() {
        let b = resolve(&lookup(&[
            ("KUBECLAW_BROKER_DATA_PLANE", "envoy"),
            ("KUBECLAW_BROKER_HEALTH_BIND", "10.1.2.3:9008"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(b.health, "10.1.2.3:9008".parse().unwrap());
        let e = resolve(&lookup(&[
            ("KUBECLAW_BROKER_DATA_PLANE", "envoy"),
            ("KUBECLAW_BROKER_HEALTH_BIND", "nonsense"),
        ]))
        .unwrap_err()
        .to_string();
        assert!(e.contains("KUBECLAW_BROKER_HEALTH_BIND"), "{e}");
    }
}
