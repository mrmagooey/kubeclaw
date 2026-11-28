//! `KUBECLAW_TURN_TOOL_CONCURRENCY` reaches the turn registry the way the binary builds it
//! (docs/specs/2026-11-08-v2-parallel-tool-calls.md 14, `the_binary_wires_turn_tool_concurrency`). This file holds ONE test because it
//! sets process environment variables. It also pins `KUBECLAW_APPROVAL_MAX_ARGS_BYTES` (docs/specs/2026-11-09-v2-approval-args-ceiling.md).

use kubeclaw_coordinator::turn::control::TurnControl;
use kubeclaw_coordinator::CoordinatorConfig;

#[test]
fn the_binary_wires_turn_tool_concurrency() {
    for (k, v) in [
        ("KUBECLAW_DATABASE_URL", "postgres://u:p@postgres:5432/k"),
        ("KUBECLAW_NAMESPACE", "ns"),
        ("KUBECLAW_CATALOG_PATH", "/c.json"),
        ("KUBECLAW_KEYRING_PATH", "/k.json"),
        ("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", "http://b/anthropic"),
        ("KUBECLAW_RESTRICTED_DNS_IP", "10.0.0.1"),
        ("KUBECLAW_WORKSPACE_INIT_IMAGE", "img"),
    ] {
        std::env::set_var(k, v);
    }
    // a NON-default value, so a forgotten `.with_tool_concurrency(..)` in the chain cannot pass by coincidence
    std::env::set_var("KUBECLAW_TURN_TOOL_CONCURRENCY", "2");
    std::env::set_var("KUBECLAW_APPROVAL_MAX_ARGS_BYTES", "8000");
    let config = CoordinatorConfig::from_env().expect("the required variables are set");
    assert_eq!(config.turn_tool_concurrency, 2);
    assert_eq!(TurnControl::from_config(&config).tool_concurrency(), 2, "from_config carries the bound");
    assert_eq!(TurnControl::from_config(&config).approval_max_args_bytes(), 8000, "from_config carries the approval ceiling");
    // a NON-default value (the default is on), so a forgotten `.with_tool_rationale(..)` cannot pass by coincidence
    std::env::set_var("KUBECLAW_TOOL_RATIONALE", "off");
    let config = CoordinatorConfig::from_env().unwrap();
    assert!(!config.tool_rationale);
    assert!(!TurnControl::from_config(&config).tool_rationale(), "from_config carries tool_rationale=false");
    std::env::remove_var("KUBECLAW_TOOL_RATIONALE");
    // the activity knobs: NON-default values (the defaults are on / 900 s), so a forgotten `.with_activity(..)` cannot pass by coincidence
    std::env::set_var("KUBECLAW_ACTIVITY", "off");
    std::env::set_var("KUBECLAW_ACTIVITY_RETENTION_SECS", "120");
    let config = CoordinatorConfig::from_env().unwrap();
    assert!(!config.activity);
    let wired = TurnControl::from_config(&config);
    assert!(!wired.activity().enabled(), "from_config carries activity=off");
    assert_eq!(wired.activity().retention(), std::time::Duration::from_secs(120), "from_config carries the retention");
    std::env::remove_var("KUBECLAW_ACTIVITY");
    std::env::remove_var("KUBECLAW_ACTIVITY_RETENTION_SECS");
    let defaults = TurnControl::from_config(&CoordinatorConfig::from_env().unwrap());
    assert!(defaults.activity().enabled());
    assert_eq!(defaults.activity().retention(), std::time::Duration::from_secs(900));
    // the subagent limits: NON-default values, so a forgotten `.with_agent_run_limits(..)` cannot pass by coincidence
    std::env::set_var("KUBECLAW_AGENT_MAX_PER_TURN", "3");
    std::env::set_var("KUBECLAW_AGENT_MAX_DEADLINE_SECONDS", "600");
    std::env::set_var("KUBECLAW_AGENT_MAX_BACKGROUND", "7");
    std::env::set_var("KUBECLAW_GATEWAY_ALLOWED_MODELS", "m1");
    std::env::set_var("KUBECLAW_AGENT_MAX_CHAIN_DEPTH", "5");
    std::env::set_var("KUBECLAW_AGENT_MAX_RUN_DEPTH", "0");
    std::env::set_var("KUBECLAW_MODEL_CONTEXT_WINDOWS", "m1=100000");
    let config = CoordinatorConfig::from_env().unwrap();
    let wired = TurnControl::from_config(&config);
    let limits = wired.agent_run_limits();
    assert_eq!(limits.max_chain_depth, 5, "from_config carries the chain depth");
    assert_eq!(limits.max_run_depth, 0, "from_config carries the run depth (non-default 0)");
    assert_eq!(limits.model_windows.get("m1"), Some(&100_000), "from_config carries the model windows");
    assert_eq!(
        (limits.max_per_turn, limits.max_deadline_seconds, limits.max_background, limits.allowed_models.clone()),
        (3, 600, 7, vec!["m1".to_string()]),
        "from_config carries the subagent limits"
    );
    for v in ["KUBECLAW_AGENT_MAX_PER_TURN", "KUBECLAW_AGENT_MAX_DEADLINE_SECONDS", "KUBECLAW_AGENT_MAX_BACKGROUND", "KUBECLAW_GATEWAY_ALLOWED_MODELS", "KUBECLAW_AGENT_MAX_CHAIN_DEPTH", "KUBECLAW_AGENT_MAX_RUN_DEPTH", "KUBECLAW_MODEL_CONTEXT_WINDOWS"] {
        std::env::remove_var(v);
    }
    let config = CoordinatorConfig::from_env().unwrap();
    let defaults = TurnControl::from_config(&config);
    assert_eq!(
        (defaults.agent_run_limits().max_per_turn, defaults.agent_run_limits().max_deadline_seconds, defaults.agent_run_limits().max_background),
        (8, 3600, 50),
        "positive control: the defaults"
    );
    assert_eq!((defaults.agent_run_limits().max_chain_depth, defaults.agent_run_limits().model_windows.len()), (3, 0));
    assert_eq!(defaults.agent_run_limits().max_run_depth, 1);
    // positive control: the default when the variable is unset
    std::env::remove_var("KUBECLAW_TURN_TOOL_CONCURRENCY");
    std::env::remove_var("KUBECLAW_APPROVAL_MAX_ARGS_BYTES");
    let config = CoordinatorConfig::from_env().unwrap();
    assert_eq!(TurnControl::from_config(&config).tool_concurrency(), 4);
    assert_eq!(TurnControl::from_config(&config).approval_max_args_bytes(), 4000);
    // the bounds the registry already carried still come through the same function
    assert_eq!(TurnControl::from_config(&config).approval_timeout(), config.approval_timeout);
    // and the binary builds its registry through it
    let bin = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/bin/kubeclaw-coordinator.rs")).unwrap();
    assert!(
        bin.contains("TurnControl::from_config(&config)"),
        "kubeclaw-coordinator.rs must build its TurnControl with TurnControl::from_config(&config)"
    );
}
