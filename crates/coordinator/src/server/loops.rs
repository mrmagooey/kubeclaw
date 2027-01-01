//! The background loops `serve` starts once the listeners are up.

use std::sync::Arc;

use kubeclaw_broker::shutdown::Shutdown;

use super::Wiring;
use crate::channel::{run_inbound_pruner, run_link_code_pruner};
use crate::task::background::BackgroundJobs;

/// Active mode only (HA R5): polls the registry generation and refreshes this replica's capability health, listing cache and `acks`
/// flags. A single replica has no writer but itself, whose own handlers already apply every change locally.
fn spawn_registry_sync(wiring: &Wiring, shutdown: &Shutdown) {
    if !wiring.deps.background.singletons().is_active() {
        return;
    }
    let targets = crate::registry_sync::SyncTargets {
        health: Arc::new(wiring.health.clone()),
        listings: wiring.gateway_state.listing_cache.clone(),
        channels: wiring.registry.clone(),
    };
    let gate = wiring.deps.background.singletons().gate().clone();
    crate::registry_sync::RegistrySync::new(wiring.pool.clone(), targets, gate).with_bus(&wiring.signal_bus).spawn(shutdown.clone());
}

/// With exports on: re-probes the bucket every 60 s (a bucket that was down at startup, or went down, comes back by itself) until shutdown.
fn spawn_export_probe(wiring: &Wiring, shutdown: &Shutdown) {
    let Some(exports) = wiring.turn_control.exports().cloned() else { return };
    let replica = wiring.deps.background.instance_id();
    let shutdown = shutdown.clone();
    tokio::spawn(async move {
        let mut stop = std::pin::pin!(shutdown.wait());
        loop {
            tokio::select! {
                _ = &mut stop => return,
                _ = tokio::time::sleep(crate::export::PROBE_EVERY) => { exports.probe(replica).await; }
            }
        }
    });
}

/// Active mode only (HA R10): the peer self-check, which connects to the lowest-id alive peer's listeners every 60 s and sets
/// `kubeclaw_peer_reachable`. Single mode has no peer and starts nothing.
fn spawn_peer_check(wiring: &Wiring, shutdown: &Shutdown) {
    if !wiring.deps.background.singletons().is_active() {
        return;
    }
    let me = wiring.deps.background.instance_id();
    Arc::new(crate::peer_check::PeerCheck::new(wiring.pool.clone(), me, shutdown.clone())).spawn();
}

/// Active mode only (HA R9): the session presence of this replica (one `channel_session` row per attached adapter session) and the watch
/// that keeps it in step with the table. Single mode builds neither and attaches sessions exactly as before.
fn spawn_session_presence(wiring: &Wiring, shutdown: &Shutdown) {
    let singletons = wiring.deps.background.singletons();
    if !singletons.is_active() {
        return;
    }
    let me = wiring.deps.background.instance_id();
    // Installed by `build_components` when there is a replica; installed here otherwise (idempotent).
    let active = crate::channel::outbound_route::install_active(&wiring.pool, &wiring.registry, &wiring.sink, me);
    let presence = active.presence().clone();
    let watch = crate::channel::session_watch::SessionWatch::new(
        wiring.pool.clone(),
        wiring.registry.clone(),
        presence.clone(),
        wiring.signal_bus.clone(),
        wiring.config.signal_poll,
        shutdown.clone(),
    );
    watch.spawn();
    spawn_outbound(wiring, active, watch, shutdown);
}

/// Active mode only (HA R9): the outbox becomes the delivery path of every must-deliver frame. The sink enqueues, the drain loop sends the rows
/// of the instances whose current session is on this replica, and the resend worker resends the unacked Ends of those instances.
fn spawn_outbound(
    wiring: &Wiring,
    active: Arc<crate::channel::outbound_route::ActiveOutbound>,
    watch: Arc<crate::channel::session_watch::SessionWatch>,
    shutdown: &Shutdown,
) {
    active.spawn_drain(watch, &wiring.signal_bus, wiring.config.signal_poll, shutdown.clone());
    crate::channel::outbox::spawn_active_worker(
        wiring.pool.clone(),
        active,
        wiring.registry.clone(),
        crate::channel::outbox::WORKER_TICK,
    );
}

/// Both modes (HA R6): the dedicated LISTEN connection and its supervised loop. A dead connection only costs consumers their wakeups
/// (each polls), so it never ends the process.
fn spawn_signal_bus(wiring: &Wiring, shutdown: &Shutdown) {
    wiring.signal_bus.spawn(wiring.config.database_url.clone(), shutdown.clone());
    // Both modes (HA R11): a LISTEN connection can go deaf without an error; the probe notices and rebuilds it.
    let probe = crate::signal_bus::Probe::new(wiring.pool.clone(), wiring.deps.background.instance_id());
    wiring.signal_bus.spawn_probe(probe, shutdown.clone());
    wiring.gateway_state.spawn_mcp_cancel_listener(&wiring.signal_bus, shutdown.clone());
    if let Some(slots) = wiring.turn_control.db_slots() {
        slots.start(shutdown.clone());
    }
    if let Some(waits) = wiring.turn_control.installed_approval_waits() {
        waits.start(shutdown.clone());
    }
}

/// Both modes (HA R6): applies admin cancels that any replica flagged on this replica's turn rows. A notify or the bus poll wakes it.
fn spawn_turn_cancel_poll(wiring: &Wiring, shutdown: &Shutdown) {
    crate::turn::cancel_poll::spawn(
        wiring.pool.clone(),
        wiring.deps.background.instance_id(),
        wiring.turn_control.clone(),
        &wiring.signal_bus,
        wiring.config.signal_poll,
        shutdown.clone(),
    );
}

/// Spawns the activity sweeper, the output-rule refresher, the heartbeat, the scheduler, the capability prober,
/// the pruners and the service, lifecycle and task-event workers. Returns the background-job registry that
/// `serve` shuts down last, and the `turn_lease` loop's handle (it ends on the shutdown signal; a caller that must release this
/// process's turn leases awaits it first, so no renewal can re-extend a released lease: docs/specs/2026-11-30-v2-durable-turns.md T9).
pub fn spawn_background_loops(
    wiring: &Wiring,
    shutdown: &Shutdown,
    gate: crate::turn::durable::Phase1Gate,
) -> (Arc<BackgroundJobs>, tokio::task::JoinHandle<()>) {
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
    // The singleton lock's watchdog (spec section 1); a hook-off or lock-less wiring (tests) has nothing to watch. Stops on the shutdown signal.
    if config.singleton_lock {
        if let Some(lock) = &wiring.singleton {
            let _singleton_loop = lock.spawn_default_loop(shutdown.clone());
        }
    }
    // The instance lock watchdog and the heartbeat start in `open_database` right after the row is written and end in `Replica::stop`;
    // the leader loops (active mode) start here and end on the shutdown signal.
    if let Some(replica) = &wiring.replica {
        let _leader_loops = replica.spawn_leader_loops(shutdown.clone(), crate::singleton::process_loss_action());
    }
    // T5: keeps this process's unfinished `turn` rows leased (every 20 s, 60 s lease); stops on the shutdown signal.
    let turn_lease = crate::turn::durable::spawn_lease_loop(pool.clone(), deps.background.instance_id(), shutdown.clone(), deps.live_turns.clone());
    // Hourly retention: the store classes, then the conversation step (needs the turn dependencies, so it starts here, not with the
    // database; the first pass is 5 minutes after start).
    crate::retention::spawn(deps.clone(), crate::retention::RetentionSettings::from_config(config), config.retention_tick_secs);
    // The activity hub's retention sweep (docs/specs/2026-11-27-v2-activity.md section 4.2); stops with the hub.
    turn_control.activity().spawn_sweeper();
    // Picks up rule edits made through another replica or directly in the database.
    output_rules.spawn_refresher(pool.clone(), crate::output_rules::REFRESH_EVERY);
    // Every replica re-reads the operator egress profiles file on change (kept on the admin state's handle, shared with the runner).
    if let Some(path) = &config.egress_profiles_path {
        let handle = wiring.admin_state.egress_profiles.clone();
        // After each applied reload, name the declaring tools and profile sandboxes the new file leaves unbound.
        let names_pool = pool.clone();
        let on_applied = move |p: std::sync::Arc<crate::egress::EgressProfiles>| {
            let pool = names_pool.clone();
            tokio::spawn(async move { crate::egress_reload::log_unbound_declared(&pool, &p).await });
        };
        let _reload = crate::egress_reload::spawn(path.clone(), handle, crate::egress_reload::RELOAD_EVERY, on_applied, shutdown.clone());
    }
    spawn_registry_sync(wiring, shutdown);
    spawn_peer_check(wiring, shutdown);
    spawn_export_probe(wiring, shutdown);
    spawn_signal_bus(wiring, shutdown);
    spawn_turn_cancel_poll(wiring, shutdown);
    spawn_session_presence(wiring, shutdown);
    crate::admin_prune::spawn(pool.clone(), deps.background.singletons().gate().clone(), shutdown.clone());
    crate::replica_prune::spawn(pool.clone(), deps.background.singletons().gate().clone(), shutdown.clone());
    tokio::spawn(crate::task::background::run_heartbeat(deps.background.clone(), pool.clone()));
    let background_for_shutdown = deps.background.clone();
    // Registered now, runs only once the startup recovery's phase 1 has fired `gate` (turn resume spec 7).
    tokio::spawn(crate::schedule::run_scheduler(deps.clone(), gate));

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
            deps.background.singletons().gate().clone(),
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

    // Retries `deleting` services, and deletes the services / keys of users that no longer exist, backend first (spec 5.6).
    let _service_reaper = crate::secrets::lifecycle::spawn_service_reaper(
        crate::secrets::lifecycle::LifecycleDeps {
            pool: pool.clone(),
            writer: secret_writer.clone(),
        },
        deps.background.singletons().gate().clone(),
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
    (background_for_shutdown, turn_lease)
}
