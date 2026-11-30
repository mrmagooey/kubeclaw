//! The background loops `serve` starts once the listeners are up.

use std::sync::Arc;

use kubeclaw_broker::shutdown::Shutdown;

use super::Wiring;
use crate::channel::{run_inbound_pruner, run_link_code_pruner};
use crate::task::background::BackgroundJobs;

/// Spawns the activity sweeper, the output-rule refresher, the heartbeat, the scheduler, the capability prober,
/// the pruners and the service, lifecycle and task-event workers. Returns the background-job registry that
/// `serve` shuts down last.
pub fn spawn_background_loops(wiring: &Wiring, shutdown: &Shutdown) -> Arc<BackgroundJobs> {
    let config = &wiring.config;
    let pool = &wiring.pool;
    let deps = &wiring.deps;
    let turn_control = &wiring.turn_control;
    let output_rules = &wiring.output_rules;
    let health = &wiring.health;
    let capabilities = &wiring.capabilities;
    let keyring = &wiring.keyring;
    let secret_writer = &wiring.secret_writer;
    // L2/L5: this process's identity, and the heartbeat that keeps its running agent_run rows leased (stopped by `shutdown_agents`).
    tracing::info!(
        instance = %deps.background.instance_id(),
        agent_run_lease = ?deps.background.agent_lease(),
        "agent run instance id"
    );
    // The activity hub's retention sweep (docs/specs/2026-11-27-v2-activity.md section 4.2); stops with the hub.
    turn_control.activity().spawn_sweeper();
    // Picks up rule edits made through another replica or directly in the database.
    output_rules.spawn_refresher(pool.clone(), crate::output_rules::REFRESH_EVERY);
    tokio::spawn(crate::task::background::run_heartbeat(deps.background.clone(), pool.clone()));
    let background_for_shutdown = deps.background.clone();
    tokio::spawn(crate::schedule::run_scheduler(deps.clone()));

    // G6c: the background capability prober (one initialize + tools/list per capability per ~30 s, or the test-only
    // KUBECLAW_CAPABILITY_PROBE_INTERVAL_SECS; stops on shutdown).
    tokio::spawn(
        crate::capability::probe::run_capability_prober(
            pool.clone(),
            health.clone(),
            capabilities.clone(),
            keyring.clone(),
            crate::capability::probe::ProbeConfig {
                interval: std::time::Duration::from_secs(config.capability_probe_interval_secs),
                ..crate::capability::probe::ProbeConfig::default()
            },
            shutdown.clone(),
        ),
    );

    // M2d follow-ups #3: `inbound_seen` (Matrix/M7 dedupe) otherwise grows
    // without bound. Its own `pool` handle, not `deps.pool.clone()` through
    // `deps` -- this loop outlives no other subsystem's shutdown ordering
    // and has no other dependency on `TurnDeps`, so there is no reason to
    // couple it to that struct.
    tokio::spawn(run_inbound_pruner(pool.clone()));
    tokio::spawn(run_link_code_pruner(pool.clone()));
    tokio::spawn(crate::turn::approval_row::run_approval_pruner(pool.clone()));

    // The admin REST API (architecture §8) -- a second listener alongside
    // the gRPC ChannelService below, its own `SqlPolicyEngine` handle (a
    // thin wrapper over a cloned `PgPool`, cheap to build a second of)
    // rather than sharing `deps.policy`'s: that field's declared type
    // (`Arc<dyn PolicyEngine + Send + Sync>`, see `turn::TurnDeps`'s doc
    // comment) doesn't unify with `AdminState::policy`'s bare
    // `Arc<dyn PolicyEngine>`, and there is no reason to fight that when a
    // second `Arc::new(..)` is one line.
    // Retries `deleting` services, and deletes the services / keys of users that no longer exist, backend first (spec 5.6).
    let _service_reaper = crate::secrets::lifecycle::spawn_service_reaper(
        crate::secrets::lifecycle::LifecycleDeps {
            pool: pool.clone(),
            writer: secret_writer.clone(),
        },
    );
    // #99: delivers principal-lifecycle events (disabled / enabled / erased) from the outbox to the capabilities that declare the hooks.
    let _lifecycle_worker = crate::lifecycle::spawn_lifecycle_worker(
        crate::lifecycle::LifecycleDeps {
            pool: pool.clone(),
            client: capabilities.clone(),
            keyring: Arc::new(keyring.clone()),
        },
        crate::lifecycle::LIFECYCLE_TICK,
    );
    // docs/specs/2026-10-28-v2-task-complete-hook.md: delivers `kubeclaw.on_task_complete` events from the task-event outbox.
    let _task_event_worker = crate::task::events::spawn_task_event_worker(
        crate::task::events::TaskEventDeps {
            pool: pool.clone(),
            client: capabilities.clone(),
            keyring: Arc::new(keyring.clone()),
            policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
            identity_token_max_bytes: config.gateway.identity_token_max_bytes,
        },
        std::time::Duration::from_secs(config.task_event_tick_secs),
    );
    background_for_shutdown
}
