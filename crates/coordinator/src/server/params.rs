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
    /// The active-mode drain window (`KUBECLAW_COORDINATOR_DRAIN_SECONDS`); zero in single mode.
    pub drain: std::time::Duration,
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
        for w in config.llm.fallback_window_warnings(&config.model_windows, context_window_tokens) {
            tracing::warn!("{w}");
        }
        for w in config.llm.fallback_capability_warnings() {
            tracing::warn!("{w}");
        }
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

        let drain = crate::config::parse_drain(
            std::env::var_os("KUBECLAW_COORDINATOR_DRAIN_SECONDS").as_deref(),
            config.mode,
        )?;

        Ok(Self {
            config,
            listener_tls,
            capability_roots,
            context_window_tokens,
            max_output_tokens,
            thinking_budget,
            large_attachment_max_bytes,
            default_system_prompt,
            drain,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{clear_all, ENV_LOCK};

    /// The variables `StartupParams::from_env` reads itself (the rest are `CoordinatorConfig`'s, cleared by `clear_all`).
    const OWN_VARS: &[&str] = &[
        "KUBECLAW_CONTEXT_WINDOW_TOKENS",
        "KUBECLAW_MAX_OUTPUT_TOKENS",
        "KUBECLAW_THINKING_BUDGET_TOKENS",
        "KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES",
        "KUBECLAW_DEFAULT_SYSTEM_PROMPT",
        "KUBECLAW_COORDINATOR_DRAIN_SECONDS",
        "KUBECLAW_LISTENER_TLS_CERT_FILE",
        "KUBECLAW_LISTENER_TLS_KEY_FILE",
        crate::capability::CA_BUNDLE_ENV,
    ];

    /// The variables a valid configuration needs (kubernetes mode, so the namespace and the two job settings too).
    const BASE: &[(&str, &str)] = &[
        ("KUBECLAW_DATABASE_URL", "postgres://u:p@postgres:5432/k"),
        ("KUBECLAW_NAMESPACE", "ns"),
        ("KUBECLAW_CATALOG_PATH", "/c.json"),
        ("KUBECLAW_KEYRING_PATH", "/k.json"),
        ("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", "http://b/anthropic"),
        ("KUBECLAW_RESTRICTED_DNS_IP", "10.0.0.1"),
        ("KUBECLAW_WORKSPACE_INIT_IMAGE", "img"),
    ];

    fn reset() {
        clear_all();
        for v in OWN_VARS {
            std::env::remove_var(v);
        }
    }

    /// Runs `from_env` under the shared environment lock with the base configuration plus `extra`, and leaves the environment clean.
    fn from_env_with(extra: &[(&str, &str)]) -> anyhow::Result<StartupParams> {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset();
        for (k, v) in BASE.iter().chain(extra) {
            std::env::set_var(k, v);
        }
        let result = StartupParams::from_env();
        reset();
        result
    }

    fn err_of(extra: &[(&str, &str)]) -> String {
        match from_env_with(extra) {
            Ok(_) => panic!("{extra:?} should stop startup"),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn active_mode_without_the_gate_stops_startup_before_the_configuration_is_otherwise_used() {
        let e = err_of(&[("KUBECLAW_COORDINATOR_MODE", "active")]);
        assert!(e.contains("KUBECLAW_COORDINATOR_MODE") && e.contains("KUBECLAW_UNSTABLE_ALLOW_ACTIVE"), "{e}");
    }

    #[test]
    fn startup_params_carry_the_drain() {
        let p = from_env_with(&[("KUBECLAW_COORDINATOR_DRAIN_SECONDS", "30")]).unwrap();
        assert_eq!(p.drain, std::time::Duration::ZERO, "single mode ignores a valid value");
        let p = from_env_with(&[
            ("KUBECLAW_COORDINATOR_MODE", "active"),
            ("KUBECLAW_UNSTABLE_ALLOW_ACTIVE", "1"),
            ("KUBECLAW_COORDINATOR_DRAIN_SECONDS", "30"),
        ])
        .unwrap();
        assert_eq!(p.drain, std::time::Duration::from_secs(30));
        let p = from_env_with(&[("KUBECLAW_COORDINATOR_MODE", "active"), ("KUBECLAW_UNSTABLE_ALLOW_ACTIVE", "1")]).unwrap();
        assert_eq!(p.drain, std::time::Duration::from_secs(120));
        assert!(err_of(&[("KUBECLAW_COORDINATOR_DRAIN_SECONDS", "601")]).contains("KUBECLAW_COORDINATOR_DRAIN_SECONDS"));
    }

    #[test]
    fn unset_parameters_take_their_defaults() {
        let p = from_env_with(&[]).unwrap();
        assert_eq!(
            p.context_window_tokens,
            crate::turn::context::DEFAULT_CONTEXT_WINDOW_TOKENS
        );
        assert_eq!(
            p.max_output_tokens,
            crate::turn::context::DEFAULT_MAX_OUTPUT_TOKENS
        );
        assert_eq!(p.thinking_budget, None);
        assert_eq!(
            p.large_attachment_max_bytes,
            crate::blob::MAX_ATTACHMENT_BYTES
        );
        assert_eq!(p.default_system_prompt, None);
        assert!(p.capability_roots.is_empty());
        assert!(p.listener_tls.is_none());
        assert_eq!(p.config.namespace, "ns", "the configuration was loaded");
    }

    #[test]
    fn valid_values_are_parsed_into_their_fields() {
        let p = from_env_with(&[
            ("KUBECLAW_CONTEXT_WINDOW_TOKENS", "100000"),
            ("KUBECLAW_MAX_OUTPUT_TOKENS", "8192"),
            ("KUBECLAW_THINKING_BUDGET_TOKENS", "2048"),
            ("KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES", "6291456"),
            ("KUBECLAW_DEFAULT_SYSTEM_PROMPT", "be brief"),
        ])
        .unwrap();
        assert_eq!(p.context_window_tokens, 100_000);
        assert_eq!(p.max_output_tokens, 8192);
        assert_eq!(p.thinking_budget, Some(2048));
        assert_eq!(p.large_attachment_max_bytes, 6_291_456);
        assert_eq!(p.default_system_prompt.as_deref(), Some("be brief"));
        // Thinking off by an explicit zero; a blank prompt is no prompt.
        let p = from_env_with(&[
            ("KUBECLAW_THINKING_BUDGET_TOKENS", "0"),
            ("KUBECLAW_DEFAULT_SYSTEM_PROMPT", "  "),
        ])
        .unwrap();
        assert_eq!((p.thinking_budget, p.default_system_prompt), (None, None));
    }

    #[test]
    fn each_invalid_value_stops_startup_naming_its_variable() {
        let too_long = "a".repeat(crate::turn::system_prompt::SYSTEM_PROMPT_MAX_BYTES + 1);
        for (var, bad) in [
            ("KUBECLAW_CONTEXT_WINDOW_TOKENS", "abc"),
            ("KUBECLAW_CONTEXT_WINDOW_TOKENS", "1000"),
            ("KUBECLAW_MAX_OUTPUT_TOKENS", "abc"),
            ("KUBECLAW_MAX_OUTPUT_TOKENS", "10"),
            ("KUBECLAW_MAX_OUTPUT_TOKENS", "999999"),
            ("KUBECLAW_THINKING_BUDGET_TOKENS", "abc"),
            ("KUBECLAW_THINKING_BUDGET_TOKENS", "100"),
            ("KUBECLAW_THINKING_BUDGET_TOKENS", "4096"),
            ("KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES", "abc"),
            ("KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES", "1"),
            ("KUBECLAW_DEFAULT_SYSTEM_PROMPT", too_long.as_str()),
        ] {
            let e = err_of(&[(var, bad)]);
            assert!(e.contains(var), "{var}={bad:.20}: {e}");
        }
    }

    /// The output limit is bounded by the window, so a window too small for the limit is refused at the limit; and the thinking budget is
    /// bounded by the output limit.
    #[test]
    fn the_parameters_are_validated_against_each_other() {
        let e = err_of(&[
            ("KUBECLAW_CONTEXT_WINDOW_TOKENS", "64000"),
            ("KUBECLAW_MAX_OUTPUT_TOKENS", "16001"),
        ]);
        assert!(e.contains("KUBECLAW_MAX_OUTPUT_TOKENS"), "{e}");
        assert!(from_env_with(&[
            ("KUBECLAW_CONTEXT_WINDOW_TOKENS", "64000"),
            ("KUBECLAW_MAX_OUTPUT_TOKENS", "16000"),
        ])
        .is_ok());
        let e = err_of(&[
            ("KUBECLAW_MAX_OUTPUT_TOKENS", "2048"),
            ("KUBECLAW_THINKING_BUDGET_TOKENS", "2048"),
        ]);
        assert!(e.contains("KUBECLAW_THINKING_BUDGET_TOKENS"), "{e}");
    }

    /// Validated first: a bad parameter is reported even when the configuration is also unusable, i.e. before the configuration is
    /// loaded; with good parameters the configuration error is what stops startup.
    #[test]
    fn the_parameters_are_checked_before_the_configuration_is_loaded() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset();
        std::env::set_var("KUBECLAW_CONTEXT_WINDOW_TOKENS", "abc");
        let e = StartupParams::from_env().err().unwrap().to_string();
        assert!(e.contains("KUBECLAW_CONTEXT_WINDOW_TOKENS"), "{e}");
        reset();
        let e = StartupParams::from_env().err().unwrap().to_string();
        assert!(e.contains("KUBECLAW_DATABASE_URL"), "{e}");
        reset();
    }

    /// D5: a model window with no room for the output limit is refused, after the configuration is loaded.
    #[test]
    fn a_model_window_without_room_for_the_output_limit_stops_startup() {
        let env = |windows: &'static str| {
            [
                ("KUBECLAW_CONTEXT_WINDOW_TOKENS", "200000"),
                ("KUBECLAW_MAX_OUTPUT_TOKENS", "50000"),
                ("KUBECLAW_MODEL_CONTEXT_WINDOWS", windows),
            ]
        };
        let e = err_of(&env("m=64000"));
        assert!(
            e.contains("KUBECLAW_MODEL_CONTEXT_WINDOWS") && e.contains("leaves no room"),
            "{e}"
        );
        let p = from_env_with(&env("m=80000")).unwrap();
        assert_eq!(p.config.model_windows.get("m"), Some(&80_000));
    }

    #[test]
    fn a_bad_listener_tls_pair_or_ca_bundle_stops_startup() {
        let e = err_of(&[("KUBECLAW_LISTENER_TLS_CERT_FILE", "/nonexistent/cert.pem")]);
        assert!(e.contains("KUBECLAW_LISTENER_TLS_KEY_FILE"), "{e}");
        // Both set, files absent: a startup error, never a plaintext fallback.
        assert!(
            from_env_with(&[
                ("KUBECLAW_LISTENER_TLS_CERT_FILE", "/nonexistent/cert.pem"),
                ("KUBECLAW_LISTENER_TLS_KEY_FILE", "/nonexistent/key.pem"),
            ])
            .is_err()
        );
        let e = err_of(&[(
            crate::capability::CA_BUNDLE_ENV,
            "/nonexistent/ca-bundle.pem",
        )]);
        assert!(e.contains(crate::capability::CA_BUNDLE_ENV), "{e}");
    }
}
