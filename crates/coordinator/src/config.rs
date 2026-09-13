use std::net::SocketAddr;

/// Coordinator configuration, read once at startup from the environment --
/// no config file, matching the pattern `reference/channel-http`'s own
/// `Config::from_env` already uses.
#[derive(Debug, Clone)]
pub struct CoordinatorConfig {
    pub grpc_bind: SocketAddr,
    /// Not consumed by Task 1's gRPC server yet, but declared now so a
    /// later task (wiring Postgres into the turn loop) does not have to
    /// edit this struct a second time.
    pub database_url: String,
}

impl CoordinatorConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        let grpc_bind = std::env::var("KUBECLAW_GRPC_BIND")
            .unwrap_or_else(|_| "0.0.0.0:9000".to_string())
            .parse()
            .map_err(|e| anyhow::anyhow!("KUBECLAW_GRPC_BIND must be a socket address: {e}"))?;
        let database_url = std::env::var("KUBECLAW_DATABASE_URL")
            .map_err(|_| anyhow::anyhow!("KUBECLAW_DATABASE_URL must be set"))?;
        Ok(CoordinatorConfig {
            grpc_bind,
            database_url,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_env_requires_database_url() {
        // Env vars are process-global, so this test only works because no
        // other test in this crate touches these two variables.
        std::env::remove_var("KUBECLAW_DATABASE_URL");
        std::env::set_var("KUBECLAW_GRPC_BIND", "127.0.0.1:19000");
        let err =
            CoordinatorConfig::from_env().expect_err("must fail without KUBECLAW_DATABASE_URL");
        assert!(err.to_string().contains("KUBECLAW_DATABASE_URL"));
        std::env::remove_var("KUBECLAW_GRPC_BIND");
    }
}
