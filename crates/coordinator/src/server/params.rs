//! Stage 1 of startup: every parameter read from the environment and the files it names, validated
//! before any database or network work.

use crate::net::ListenerTls;
use crate::CoordinatorConfig;

/// What stage 1 produced, in the order the old single function read it.
pub struct StartupParams {
    pub config: CoordinatorConfig,
    pub listener_tls: Option<ListenerTls>,
    pub capability_roots: Vec<reqwest::Certificate>,
    pub context_window_tokens: u32,
    pub max_output_tokens: u32,
    pub thinking_budget: Option<u32>,
    pub large_attachment_max_bytes: usize,
    pub default_system_prompt: Option<String>,
}

impl StartupParams {
    /// Parses and validates the environment, loads the configuration, the listener TLS material and the
    /// capability CA roots. Any failure stops startup.
    pub fn from_env() -> anyhow::Result<Self> {
        // Validated FIRST, before any DB or network work (spec §8, D3): a
        // deployment configured with an unusable window should fail fast at
        // startup, not partway through its first turn once `TurnDeps` is
        // already built and traffic is already flowing.
        let context_window_tokens = crate::turn::context::parse_context_window(
            std::env::var("KUBECLAW_CONTEXT_WINDOW_TOKENS")
                .ok()
                .as_deref(),
        )?;
        // The output limit is bounded by the window (a quarter of it), so it is parsed right after it and before any DB or network work.
        let max_output_tokens = crate::turn::context::parse_max_output_tokens(
            std::env::var("KUBECLAW_MAX_OUTPUT_TOKENS").ok().as_deref(),
            context_window_tokens,
        )?;
        // Opt-in model thinking: validated against the output limit, before any DB or network work.
        let thinking_budget = crate::turn::context::parse_thinking_budget(
            std::env::var("KUBECLAW_THINKING_BUDGET_TOKENS").ok().as_deref(),
            max_output_tokens,
        )?;
        let large_attachment_max_bytes = crate::blob::parse_large_attachment_max_bytes(
            std::env::var("KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES")
                .ok()
                .as_deref(),
        )?;
        // An oversized default prompt stops startup, never truncated (spec §3.2).
        let default_system_prompt =
            crate::turn::system_prompt::default_system_prompt_from_env(|k| {
                std::env::var(k).ok()
            })?;

        // `load` also installs the OIDC clock-skew leeway, before any OidcVerifier is built.
        let config = CoordinatorConfig::load()?;
        // A model window with no room for the output limit would let a subagent run never make progress (D5): refuse at startup.
        crate::config::validate_model_windows(&config.model_windows, max_output_tokens)?;
        // Optional TLS on 9000/9001/9002 (docs/INSTALL.md "Listener TLS"). Loaded eagerly so a bad
        // file is a startup error, never a silent plaintext fallback.
        let listener_tls = match &config.listener_tls {
            Some(f) => {
                let t = crate::net::ListenerTls::load(&f.cert_file, &f.key_file)?;
                tracing::info!("TLS enabled on the gRPC, blob and admin listeners");
                Some(t)
            }
            None => {
                tracing::info!(
                    "listener TLS not configured: gRPC, blob and admin listeners are plaintext"
                );
                None
            }
        };

        // G6a: operator CA roots for capability endpoints. Read ONCE, here, before the database and before any listener:
        // a bad bundle stops the process (never a silent fallback to system roots), and the ONE client built from it below
        // is shared by the turn loop and the gateway's `/mcp` callee dials (SD12).
        let capability_roots = match std::env::var_os(crate::capability::CA_BUNDLE_ENV) {
            Some(path) => {
                crate::capability::load_extra_roots(std::path::Path::new(&path))?
            }
            None => Vec::new(),
        };

        Ok(Self {
            config,
            listener_tls,
            capability_roots,
            context_window_tokens,
            max_output_tokens,
            thinking_budget,
            large_attachment_max_bytes,
            default_system_prompt,
        })
    }
}
