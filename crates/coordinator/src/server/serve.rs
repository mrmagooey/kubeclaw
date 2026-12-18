//! Stages 8-11 of startup and the run: the listeners, the background loops, the gRPC server and the drain.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Context;
use kubeclaw_broker::shutdown::{drain_deadline, Shutdown};
use tokio::sync::watch;
use tonic::transport::Server;

use super::loops::spawn_background_loops;
use super::Wiring;
use crate::channel::ChannelServiceImpl;
use crate::{admin_router, AdminState, BlobState};
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;

/// F1 follow-up (att-f1-brief.md): header-read timeout shared by the
/// admin and blob HTTP listeners (see `serve_admin`/`serve_blob` below,
/// which both go through `crate::net::serve_with_header_timeout`
/// to reach it) -- guards against a client that trickles the request
/// line/headers themselves (slowloris). NOT applied to the gRPC listener,
/// see `GRPC_HTTP2_KEEPALIVE_INTERVAL`'s doc comment below.
pub(super) const HEADER_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long open gRPC `Session` streams get to wind down after SIGTERM before
/// they are severed (see `serve`).
const GRPC_SESSION_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// F1 follow-up: gRPC (:9000) HTTP2 keepalive ping interval. The gRPC
/// `ChannelService` holds LONG-LIVED bidirectional streams (channel
/// `Register` sessions) -- a whole-request timeout (tonic's own
/// `Server::timeout()`) would apply to those streams too and silently end
/// every live channel session at this duration, so this deliberately does
/// NOT set one. HTTP2 keepalive pings instead reap a dead/stalled peer
/// (dropped connection, hung client) without touching a healthy
/// long-lived stream.
const GRPC_HTTP2_KEEPALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// How long a gRPC peer has to ack a keepalive ping before the connection
/// is considered dead and closed. Paired with
/// `GRPC_HTTP2_KEEPALIVE_INTERVAL` above.
const GRPC_HTTP2_KEEPALIVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// TCP-level keepalive on the gRPC listener, alongside the HTTP2-level
/// keepalive above -- catches a peer whose TCP connection has gone dark
/// below the HTTP2 layer entirely (e.g. a dropped network path with no
/// RST/FIN ever delivered).
const GRPC_TCP_KEEPALIVE: std::time::Duration = std::time::Duration::from_secs(60);

/// How long `serve` waits for the startup recovery's phase 1 before it fires the scheduler's gate itself and serves.
const STARTUP_PHASE1_CAP: std::time::Duration = std::time::Duration::from_secs(30);

/// How long the end of `serve` waits for the `turn_lease` loop to stop before releasing the leases anyway.
const TURN_LEASE_STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// The address each listener bound, published by [`serve`] right after the bind when a caller passes a sender.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct BoundAddrs {
    pub gateway: Option<SocketAddr>,
    pub metrics: Option<SocketAddr>,
    pub admin: Option<SocketAddr>,
    pub blob: Option<SocketAddr>,
    pub grpc: Option<SocketAddr>,
}

fn publish(bound: &Option<Arc<watch::Sender<BoundAddrs>>>, set: impl FnOnce(&mut BoundAddrs)) {
    if let Some(tx) = bound {
        tx.send_modify(set);
    }
}

/// Binds the listeners, starts the background loops, serves gRPC until shutdown and drains.
/// `bound` is for tests (production passes `None`): each listener's address is published right after its bind.
///
/// An error return before the drain (a bind failure, the gRPC server failing) stops the replica first, so its row is marked stopped.
pub async fn serve(
    mut wiring: Wiring,
    shutdown: Shutdown,
    serving: Arc<std::sync::atomic::AtomicBool>,
    bound: Option<watch::Sender<BoundAddrs>>,
) -> anyhow::Result<()> {
    let result = serve_inner(&mut wiring, shutdown, serving, bound).await;
    if result.is_err() {
        if let Some(replica) = wiring.replica.take() {
            replica.stop(&wiring.pool).await;
        }
    }
    result
}

async fn serve_inner(
    wiring: &mut Wiring,
    shutdown: Shutdown,
    serving: Arc<std::sync::atomic::AtomicBool>,
    bound: Option<watch::Sender<BoundAddrs>>,
) -> anyhow::Result<()> {
    let bound = bound.map(Arc::new);
    let config = &wiring.config;
    let turn_control = &wiring.turn_control;
    let listener_tls = &wiring.listener_tls;
    let deps = &wiring.deps;
    let secret_writer = &wiring.secret_writer;
    let Listeners { gateway: gateway_listener, metrics: metrics_listener } = bind_listeners(config, &bound).await?;
    // Graceful shutdown (the signal handler is installed by the binary's `run_server`): stop accepting on
    // every listener and let in-flight HTTP exchanges finish, bounded by
    // `drain_deadline()` (see the end of `serve`). gRPC sessions and
    // streams still open at the deadline are severed at exit, by design.
    serving.store(true, std::sync::atomic::Ordering::SeqCst);
    // The process signal is `shutdown`; everything below that serves or works waits on the derived `stop`, which fires when the drain
    // returns (HA-D22): at once in single mode or with a drain window of zero, so single mode behaves as before.
    let (stop_trigger, stop) = Shutdown::channel();
    // Never dropped: a dropped trigger also resolves `stop.wait()`, so an early error return of this function (a bind failure) would
    // make every listener believe the drain was over, and the gateway supervisor would exit(1) before the caller logged the real error.
    let stop_trigger = Arc::new(std::mem::ManuallyDrop::new(stop_trigger));
    // With no drain to run, `stop` follows the signal from here on (HA R11 fix wave M1): a signal during the startup recovery or
    // `mark_started` stops the listeners, loops and admission at once, as before R11. `drain_then_stop` fires it again, harmlessly.
    if wiring.config.mode == crate::config::CoordinatorMode::Single || wiring.drain.is_zero() {
        let (signal, trigger) = (shutdown.clone(), stop_trigger.clone());
        tokio::spawn(async move {
            signal.wait().await;
            trigger.fire();
        });
    }
    {
        let logged = shutdown.clone();
        tokio::spawn(async move {
            logged.wait().await;
            tracing::info!("shutdown signal received; draining");
        });
    }
    {
        // On shutdown `TurnControl::shutdown` refuses every NEW message (`turn_error`) and tells the
        // queued ones' waiters to stop (a queued inbound row stays `queued` for the next process when the queued gate allows, else it
        // ends `turn_error`); it does not touch a RUNNING turn. This task runs on its own,
        // concurrently with (not after) the gRPC drain below, so an `Inbound` that arrives during
        // `GRPC_SESSION_GRACE` is already refused with `turn_error`, not run.
        let tc = turn_control.clone();
        let s = stop.clone();
        tokio::spawn(async move {
            s.wait().await;
            tc.shutdown();
        });
    }
    let gateway_task = tokio::spawn(supervise_gateway(
        serve_gateway(gateway_listener, wiring.gateway_state.clone(), stop.clone()),
        stop.clone(),
        |code| std::process::exit(code),
    ));

    // Unsupervised by design: if this server exits with an error it is only logged below, so scraping stops but the coordinator keeps
    // running (the metrics are an observability aid, not worth taking the control plane down for).
    if let Some(listener) = metrics_listener {
        let s = stop.clone();
        tokio::spawn(async move {
            tracing::info!(bind = ?listener.local_addr().ok(), "metrics listening");
            if let Err(e) = crate::net::serve_with_header_timeout(
                listener,
                crate::metrics::router(),
                HEADER_READ_TIMEOUT,
                s,
            )
            .await
            {
                tracing::error!(error = %e, "metrics listener exited");
            }
        });
    }
    // Spec 5.2: users store keys by chatting. The command is consumed regardless (P1); this enables storing.
    let service = ChannelServiceImpl::new(wiring.registry.clone(), deps.clone(), wiring.sink.clone()).with_secret_chat(Arc::new(
        crate::secrets::chat::SecretChat::new(secret_writer.clone()),
    ))
    .with_self_erase(crate::self_erase::SelfErase {
        writer: secret_writer.clone(),
        enabled: config.self_erase,
    });

    // Turn resume spec 7, in this exact order. (1) The gate the scheduler (and with it `task_tick`) waits on.
    let phase1_gate = crate::turn::durable::Phase1Gate::new();
    // (2) `turn_lease` and every loop unrelated to turns start now; the scheduler is registered (its loop exists) but holds back until
    // phase 1 fires the gate. `_turn_lease_loop` resolves once the `turn_lease` loop has stopped on shutdown; recovery's `release_leases`
    // (T9) awaits it.
    let (background_for_shutdown, turn_lease_loop) = spawn_background_loops(wiring, &stop, phase1_gate.clone());
    start_recovery(wiring, &stop, &phase1_gate).await;
    // The admin REST API (architecture §8) -- a second listener alongside the gRPC ChannelService below. Its `AdminState` (built in
    // `build_wiring`) has its own `SqlPolicyEngine` handle (a thin wrapper over a cloned `PgPool`, cheap to build a second of)
    // rather than sharing `deps.policy`'s: that field's declared type (`Arc<dyn PolicyEngine + Send + Sync>`, see
    // `turn::TurnDeps`'s doc comment) doesn't unify with `AdminState::policy`'s bare `Arc<dyn PolicyEngine>`.
    let admin_state = wiring.admin_state.clone();
    let admin_bound = bound.clone();
    let admin_bind = config.admin_bind;
    let admin_shutdown = stop.clone();
    let admin_tls = listener_tls.as_ref().map(|t| t.acceptor.clone());
    let admin_task = tokio::spawn(async move {
        if let Err(e) = serve_admin(admin_bind, admin_state, admin_shutdown, admin_tls, admin_bound).await {
            tracing::error!(error = %e, "admin REST server exited");
        }
    });

    let blob_task = start_blob(wiring.early_health.take(), wiring, &stop, &bound);

    tracing::info!(bind = %config.grpc_bind, namespace = %config.namespace, "kubeclaw-coordinator starting");
    // The gRPC surface is one long-lived bidi `Session` stream per channel
    // adapter, which never finishes on its own, so waiting for streams to end
    // would burn the whole drain deadline on every rollout. The server stops
    // accepting (GOAWAY) at once; sessions get `GRPC_SESSION_GRACE` to wind
    // down and are then severed (adapters reconnect, as after any restart).
    let router = grpc_router(listener_tls.as_ref(), service).await?;
    // Bound here, not inside tonic, so a bind failure is an error before the replica is marked ready and the address can be published.
    let listener = tokio::net::TcpListener::bind(config.grpc_bind)
        .await
        .with_context(|| format!("binding the gRPC listener on {}", config.grpc_bind))?;
    publish(&bound, |b| b.grpc = listener.local_addr().ok());
    let incoming = tonic::transport::server::TcpIncoming::from_listener(listener, true, Some(GRPC_TCP_KEEPALIVE))
        .map_err(|e| anyhow::anyhow!("binding the gRPC listener on {}: {e}", config.grpc_bind))?;
    // The blob handoff and the gRPC bind are done (the admin listener binds in its own task, a few milliseconds behind): now the
    // replica row becomes ready and `/readyz` may follow the database check.
    mark_started(wiring).await?;
    let grpc = router.serve_with_incoming_shutdown(incoming, stop.clone().wait());
    let grpc_served = kubeclaw_broker::shutdown::with_deadline(grpc, stop.clone(), GRPC_SESSION_GRACE);
    tokio::pin!(grpc_served);
    // The drain runs concurrently with the gRPC server (its sessions stay open until `stop`). A gRPC server that returns first (an
    // error) ends `serve` at once, as before the drain existed.
    let served = {
        let drain_driver = drain_then_stop(&*wiring, shutdown.clone(), &stop_trigger);
        tokio::pin!(drain_driver);
        tokio::select! {
            r = &mut grpc_served => r,
            () = &mut drain_driver => grpc_served.await,
        }
    };
    match served {
        Ok(served) => served?,
        Err(_) => tracing::info!(
            grace = ?GRPC_SESSION_GRACE,
            "gRPC sessions still open after the grace period; severing them"
        ),
    }
    shutdown_sequence(wiring, stop, (admin_task, blob_task, gateway_task), background_for_shutdown, turn_lease_loop).await;
    Ok(())
}

/// Waits for the process signal, runs the drain when this is an active replica with a drain window, then fires `stop`.
async fn drain_then_stop(wiring: &Wiring, shutdown: Shutdown, stop: &kubeclaw_broker::shutdown::Trigger) {
    shutdown.wait().await;
    if wiring.config.mode == crate::config::CoordinatorMode::Active && !wiring.drain.is_zero() {
        super::drain::run(wiring, wiring.drain).await;
    }
    stop.fire();
}

/// The turn recovery of this process: its claim policy uses the one lock probe of the process's [`Singletons`](crate::singletons::Singletons)
/// (HA-D7), never a probe of its own. `doc(hidden)` pub so a test can bind that to the value `serve` actually runs.
#[doc(hidden)]
pub fn build_recovery(wiring: &Wiring) -> crate::turn::recovery::Recovery {
    let config = &wiring.config;
    let deps = &wiring.deps;
    // One lock probe per process: the singleton duties and recovery share it (HA-D7).
    let probe = deps.background.singletons().probe().clone();
    crate::turn::recovery::Recovery::new(
        deps.clone(),
        wiring.sink.clone(),
        std::time::Duration::from_secs(config.turn_recovery_max_age_secs),
    )
    .with_resume(
        config.turn_max_resumes,
        std::time::Duration::from_secs(config.turn_resume_max_age_secs),
    )
    // Single mode probes too: a process that died less than a heartbeat window ago still has a live-looking row, and only its free
    // instance lock proves it gone. Only active mode staggers the claim.
    .with_claims(match config.mode {
        crate::config::CoordinatorMode::Active => match wiring.replica.as_ref() {
            Some(r) => crate::turn::recovery::ClaimPolicy::active(probe, r.version()),
            None => crate::turn::recovery::ClaimPolicy::probing(probe),
        },
        crate::config::CoordinatorMode::Single => crate::turn::recovery::ClaimPolicy::probing(probe),
    })
    // The periodic loop starts when the 30 s cap may have fired the gate while phase 1 still batches: its passes wait for the startup task.
    .await_startup()
}

/// Startup turn recovery (turn resume spec 7, steps 3 to 5) and the durable self-erase resume, started once before the listeners below.
async fn start_recovery(wiring: &Wiring, shutdown: &Shutdown, phase1_gate: &crate::turn::durable::Phase1Gate) {
    let config = &wiring.config;
    let deps = &wiring.deps;
    let secret_writer = &wiring.secret_writer;
    // T15 (docs/specs/2026-11-30-v2-durable-turns.md): restart recovery. Everything it needs exists by now: `build_wiring` installed the
    // registry's outbound wiring and acks flags (`wire`, `load_acks_flags`) and `set_control`, and the loop registry is up. It runs ONCE
    // here, before the gRPC listener below serves, so a recovered queued turn precedes new inbounds of its key and the Ends of the
    // previous process's turns are buffered or stored before any adapter reconnects; then the `turn_recovery` loop repeats the claim (every 30 s in single mode, every 5 s in active mode).
    // (3) Phase 1 (claim the rows of dead owners, decide, take over, reserve the slots; in single mode the previous process is dead because
    // this process holds the singleton lock, docs/specs/2026-12-02-v2-runtime-safety.md S1, in active mode the instance liveness and lock say so) runs as its own task holding a signal that fires the
    // gate on EVERY exit (success, an error return, a panic); phase 2 (heal, End sends, the resumed runs) continues in that task.
    let recovery = build_recovery(wiring);
    {
        let recovery = recovery.clone();
        let signal = phase1_gate.signal();
        tokio::spawn(async move {
            match crate::turn::recovery::recover_startup(&recovery, signal).await {
                Ok(c) if c != Default::default() => tracing::info!(?c, "startup turn recovery settled rows"),
                Ok(_) => {}
                // Not fatal, but not retried either: the claim was already retried with backoff, and the periodic loop claims what is left
                // (it decides each `running` row again, so it may resume it); the lazy heal still covers an orphan `tool_use`.
                Err(e) => tracing::error!(error = %e, "startup turn recovery failed after its retries; the rows it did not reach are claimed by the periodic turn_recovery loop"),
            }
        });
    }
    // (4) A bounded WAIT for phase 1, never a cancellation: the task keeps running past the cap and finishes its sends and admissions
    // (cancelling it after its claim transaction committed would leave rows ended with no End routed and taken-over rows never admitted).
    // On the cap the gate is fired here so the scheduler and the listeners are not held back by a slow database.
    if !crate::turn::durable::wait_gate_or_fire(phase1_gate, STARTUP_PHASE1_CAP).await {
        tracing::warn!("startup turn recovery phase 1 still running after 30 s; starting the scheduler and serving");
    }
    // Durable self-erase (risk 425): a confirmed self-erase a restart interrupted is finished by the leader, after phase 1, off the
    // serving path, and again at each later promotion (HA-D7). Runs whatever `KUBECLAW_SELF_ERASE` says now: the user was already told.
    tokio::spawn(crate::self_erase::run_on_leadership(
        deps.clone(),
        secret_writer.clone(),
        deps.background.singletons().gate().clone(),
        shutdown.clone(),
    ));
    // (5) The periodic loop, then the listeners below.
    crate::turn::recovery::spawn_recovery_loop(recovery, shutdown.clone(), config.recovery_tick);
}

/// Starts the blob listener: the health-only listener already on the port is handed the real router at once (synchronously, so the
/// handoff is done before the replica is marked ready), else `serve_blob` binds as before.
fn start_blob(
    early_health: Option<super::EarlyHealth>,
    wiring: &Wiring,
    shutdown: &Shutdown,
    bound: &Option<Arc<watch::Sender<BoundAddrs>>>,
) -> tokio::task::JoinHandle<()> {
    if let Some(early) = early_health {
        // `/readyz` merges outside the router's timeout and concurrency layers, like the `/healthz` already merged by `blob_router`.
        let app = crate::blob_router(wiring.blob_state.clone()).merge(crate::net::readyz_router(wiring.readiness.clone()));
        publish(bound, |b| b.blob = Some(early.addr()));
        tracing::info!(bind = %early.addr(), "attachment blob upload server listening");
        return early.handoff(app, shutdown.clone());
    }
    let (state, readiness) = (wiring.blob_state.clone(), wiring.readiness.clone());
    let (bind, shutdown, bound) = (wiring.config.blob_bind, shutdown.clone(), bound.clone());
    let tls = wiring.listener_tls.as_ref().map(|t| t.acceptor.clone());
    tokio::spawn(async move {
        if let Err(e) = serve_blob(bind, state, readiness, shutdown, tls, bound).await {
            tracing::error!(error = %e, "blob upload server exited");
        }
    })
}

/// HA-D4 step 6, right before the gRPC server is awaited: the replica row becomes ready, and `/readyz` may follow the database check.
async fn mark_started(wiring: &Wiring) -> anyhow::Result<()> {
    if let Some(replica) = &wiring.replica {
        replica.mark_ready(&wiring.pool).await?;
    }
    wiring.readiness.mark_started();
    Ok(())
}

/// The gRPC server: the health service (grpc.health.v1) and the `ChannelService`, with the listener TLS and keepalives.
async fn grpc_router(
    listener_tls: Option<&crate::net::ListenerTls>,
    service: ChannelServiceImpl,
) -> anyhow::Result<tonic::transport::server::Router> {
    // Standard gRPC health service (grpc.health.v1) for the kubelet's grpc probe: SERVING from
    // here on, since every dependency the listener needs was initialised above.
    let (mut health_reporter, health_service) = tonic_health::server::health_reporter();
    health_reporter
        .set_serving::<ChannelServiceServer<ChannelServiceImpl>>()
        .await;
    let mut grpc_builder = Server::builder();
    if let Some(t) = listener_tls {
        grpc_builder = grpc_builder
            .tls_config(t.grpc.clone())
            .context("configuring gRPC listener TLS")?;
    }
    Ok(grpc_builder
        .http2_keepalive_interval(Some(GRPC_HTTP2_KEEPALIVE_INTERVAL))
        .http2_keepalive_timeout(Some(GRPC_HTTP2_KEEPALIVE_TIMEOUT))
        .tcp_keepalive(Some(GRPC_TCP_KEEPALIVE))
        .add_service(health_service)
        .add_service(crate::channel::channel_server(service)))
}

/// The early-bound listeners (gateway, metrics), returned by [`bind_listeners`].
struct Listeners {
    gateway: tokio::net::TcpListener,
    metrics: Option<tokio::net::TcpListener>,
}

/// Binds the gateway listener and, when configured, the metrics listener, publishing each address to `bound`.
async fn bind_listeners(
    config: &crate::CoordinatorConfig,
    bound: &Option<Arc<watch::Sender<BoundAddrs>>>,
) -> anyhow::Result<Listeners> {
    // Bound inline: a bind failure aborts startup rather than leaving a
    // coordinator running with no gateway.
    let gateway_bind = config.gateway_bind;
    let gateway_listener = tokio::net::TcpListener::bind(gateway_bind)
        .await
        .with_context(|| format!("binding workload gateway listener on {gateway_bind}"))?;
    publish(bound, |b| b.gateway = gateway_listener.local_addr().ok());
    // Opt-in (`KUBECLAW_METRICS_BIND`), bound inline for the same reason: a configured listener that cannot bind is fatal.
    let metrics_listener = match config.metrics_bind {
        Some(bind) => Some(
            tokio::net::TcpListener::bind(bind)
                .await
                .with_context(|| format!("binding metrics listener on {bind}"))?,
        ),
        None => None,
    };
    if let Some(l) = &metrics_listener {
        publish(bound, |b| b.metrics = l.local_addr().ok());
    }
    Ok(Listeners { gateway: gateway_listener, metrics: metrics_listener })
}

/// The end of [`serve`], run once the shutdown signal has fired and the gRPC server has returned (an early error return of `serve`
/// skips it). In order: the admin, blob and gateway HTTP listeners drain, bounded by the drain deadline; the background subagent
/// runs stop; the `turn_lease` loop is awaited and this process's turn leases are released; last, the singleton lock is released,
/// so a successor claims this process's rows only after nothing here writes any more.
async fn shutdown_sequence(
    wiring: &mut Wiring,
    shutdown: Shutdown,
    http_tasks: (
        tokio::task::JoinHandle<()>,
        tokio::task::JoinHandle<()>,
        tokio::task::JoinHandle<()>,
    ),
    background_for_shutdown: Arc<crate::task::background::BackgroundJobs>,
    turn_lease_loop: tokio::task::JoinHandle<()>,
) {
    let (admin_task, blob_task, gateway_task) = http_tasks;
    let pool = &wiring.pool;
    let deps = &wiring.deps;
    // The HTTP listeners (admin, blob, gateway) drain their in-flight
    // requests. Nothing here waits for TURNS: a running turn (channel-driven or a detached
    // scheduled one) is cut at process exit with NO OutboundEnd, queued inbound messages were already
    // left `queued` for the next process (or released with `turn_error` when the queued gate says
    // they could not survive: `TurnControl::shutdown`, above), and adapters replay what they
    // never saw an End for (at-least-once before start, spec D4). Background tasks
    // (scheduler, pruner, ...) hold no state that needs flushing -- every turn/schedule write
    // is already committed to Postgres -- so process exit ends them.
    let drain = async {
        let _ = tokio::join!(admin_task, blob_task, gateway_task);
    };
    // Hitting the deadline is normal (long streams outlive it by design):
    // warn and exit 0, severing whatever is left.
    // (Test-only: KUBECLAW_DRAIN_DEADLINE_SECS shortens it; see
    // `shutdown::drain_deadline`.)
    let deadline = drain_deadline();
    match kubeclaw_broker::shutdown::with_deadline(drain, shutdown, deadline).await {
        Ok(()) => tracing::info!("shutdown complete"),
        Err(e) => tracing::warn!(
            deadline = ?deadline,
            "{e}; severing remaining connections"
        ),
    }
    // L11: the background subagent runs are stopped without a write, then this process's leases are released, so the next process
    // recovers their rows on its first pass instead of one lease later.
    background_for_shutdown.shutdown_agents(pool).await;
    // T9: hand this process's unfinished turn rows over at once, so the next process's startup recovery ends them `interrupted` and sends
    // their Ends immediately instead of one lease later. The `turn_lease` loop stops on the shutdown signal; awaiting its handle (briefly)
    // guarantees no later renewal re-extends a released lease. This runs only when `serve` reaches its end: an early return above (a gRPC
    // server error) skips it, and the rows then lapse after one lease (60 s) and are recovered the same way.
    if tokio::time::timeout(TURN_LEASE_STOP_WAIT, turn_lease_loop).await.is_err() {
        tracing::warn!("the turn_lease loop did not stop in time; releasing the turn leases anyway");
    }
    // In-flight turns (recovered ones included) are cut at exit, not drained (T9): this only hands their rows over, and the next process's
    // recovery settles them (`interrupted`). Nothing tracks the detached recovered runs.
    match kubeclaw_store::turn::release_leases(pool, deps.background.instance_id()).await {
        Ok(n) => tracing::info!(rows = n, "released this process's turn leases"),
        Err(e) => tracing::warn!(error = %e, "releasing the turn leases failed; they lapse after one lease"),
    }
    // The replica row: `stopped_at` set, the leader session and then the instance lock released (peers see a stopped row before a takeable
    // lock), still before the singleton lock.
    if let Some(replica) = wiring.replica.take() {
        replica.stop(pool).await;
    }
    // Last: a successor may claim this process's rows only once nothing here writes any more (docs/specs/2026-12-02-v2-runtime-safety.md S3).
    // The `singleton_lock` loop stopped on the shutdown signal above; an early return from `serve` drops the lock instead, which closes
    // its connection.
    if let Some(lock) = wiring.singleton.take() {
        lock.release().await;
        tracing::info!("released the singleton lock");
    }
}

/// Serves the admin REST API (architecture §8) on its own bind address --
/// via `net::serve_with_header_timeout` rather than a plain `axum::serve`
/// loop (F1 follow-up: `axum::serve` doesn't expose hyper's
/// `header_read_timeout`, see that function's doc comment). The
/// whole-request timeout itself is wired inside `admin_router` from
/// `AdminState::request_timeout`.
async fn serve_admin(
    bind: std::net::SocketAddr,
    state: Arc<AdminState>,
    shutdown: Shutdown,
    tls: Option<tokio_rustls::TlsAcceptor>,
    bound: Option<Arc<watch::Sender<BoundAddrs>>>,
) -> anyhow::Result<()> {
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding admin REST listener on {bind}"))?;
    publish(&bound, |b| b.admin = listener.local_addr().ok());
    tracing::info!(%bind, "admin REST API listening");
    crate::net::serve_maybe_tls(listener, app, HEADER_READ_TIMEOUT, shutdown, tls)
        .await
        .context("serving admin REST API")?;
    Ok(())
}

/// Serves the attachment blob upload server (spec A3) on its own bind
/// address -- the port M2a's manifest always declared but nothing ever
/// listened on (`CoordinatorConfig::blob_bind`'s doc comment). Via
/// `net::serve_with_header_timeout`, same reasoning as `serve_admin`
/// above; the whole-request timeout and concurrency cap are wired inside
/// `blob_router` from `BlobState`'s fields.
async fn serve_blob(
    bind: std::net::SocketAddr,
    state: Arc<BlobState>,
    readiness: crate::readiness::Readiness,
    shutdown: Shutdown,
    tls: Option<tokio_rustls::TlsAcceptor>,
    bound: Option<Arc<watch::Sender<BoundAddrs>>>,
) -> anyhow::Result<()> {
    // `/readyz` merges outside the router's timeout and concurrency layers, like the `/healthz` already merged by `blob_router`.
    let app = crate::blob_router(state).merge(crate::net::readyz_router(readiness));
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding blob upload listener on {bind}"))?;
    publish(&bound, |b| b.blob = listener.local_addr().ok());
    tracing::info!(%bind, "attachment blob upload server listening");
    crate::net::serve_maybe_tls(listener, app, HEADER_READ_TIMEOUT, shutdown, tls)
        .await
        .context("serving attachment blob upload server")?;
    Ok(())
}

/// The gateway is a startup invariant (a bind failure aborts startup), so it must
/// not die silently afterwards either: when `serve` returns for any reason, log and
/// call `exit(1)` so Kubernetes restarts the pod. `exit` is injected for tests.
/// An `Ok` return is only legitimate once graceful shutdown has been requested
/// (the drain finished); before that it is as fatal as an `Err`.
async fn supervise_gateway(
    serve: impl std::future::Future<Output = anyhow::Result<()>>,
    shutdown: Shutdown,
    exit: impl FnOnce(i32),
) {
    let result = serve.await;
    if matches!(result, Ok(())) && shutdown.is_triggered() {
        return;
    }
    match result {
        Err(e) => {
            tracing::error!(error = %e, "workload gateway exited; terminating the coordinator")
        }
        Ok(()) => tracing::error!("workload gateway stopped serving; terminating the coordinator"),
    }
    exit(1);
}

/// Serves the workload gateway (spec §4.4) on its own bind address, same
/// shape as `serve_blob`.
async fn serve_gateway(
    listener: tokio::net::TcpListener,
    state: Arc<crate::gateway::GatewayState>,
    shutdown: Shutdown,
) -> anyhow::Result<()> {
    if state.config.run_scope == crate::gateway::scope::ScopeMode::Audit {
        tracing::warn!("run scope is in audit mode: out-of-scope nested calls are allowed and audited");
    }
    let app = crate::gateway::router(state);
    tracing::info!(bind = ?listener.local_addr().ok(), "workload gateway listening");
    crate::net::serve_with_header_timeout(
        listener,
        app,
        HEADER_READ_TIMEOUT,
        shutdown,
    )
    .await
    .context("serving workload gateway")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn supervise_gateway_exits_when_the_listener_stops_and_not_before() {
        let exited = std::sync::atomic::AtomicI32::new(0);
        // Positive control: a still-serving future never triggers the exit.
        let (trigger, shutdown) = Shutdown::channel();
        let pending = supervise_gateway(
            std::future::pending::<anyhow::Result<()>>(),
            shutdown.clone(),
            |c| exited.store(c, std::sync::atomic::Ordering::SeqCst),
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), pending)
                .await
                .is_err()
        );
        assert_eq!(exited.load(std::sync::atomic::Ordering::SeqCst), 0);
        // A post-startup serve error exits non-zero.
        supervise_gateway(
            async { Err(anyhow::anyhow!("accept loop died")) },
            shutdown.clone(),
            |c| exited.store(c, std::sync::atomic::Ordering::SeqCst),
        )
        .await;
        assert_eq!(exited.load(std::sync::atomic::Ordering::SeqCst), 1);
        // A clean return is just as fatal: the gateway is gone either way.
        exited.store(0, std::sync::atomic::Ordering::SeqCst);
        supervise_gateway(async { Ok(()) }, shutdown.clone(), |c| {
            exited.store(c, std::sync::atomic::Ordering::SeqCst)
        })
        .await;
        assert_eq!(exited.load(std::sync::atomic::Ordering::SeqCst), 1);
        // ...unless shutdown was requested: then a clean drain is expected
        // and must NOT take the process down with exit(1).
        exited.store(0, std::sync::atomic::Ordering::SeqCst);
        trigger.fire();
        supervise_gateway(async { Ok(()) }, shutdown.clone(), |c| {
            exited.store(c, std::sync::atomic::Ordering::SeqCst)
        })
        .await;
        assert_eq!(exited.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// The gateway supervisor is handed the derived `stop` (HA-D22): the process signal alone (a drain in progress) does not make a
    /// clean return legitimate, the stop after the drain does.
    #[tokio::test]
    async fn supervise_gateway_accepts_a_stop_after_the_drain() {
        let exited = std::sync::atomic::AtomicI32::new(0);
        let (signal, _shutdown) = Shutdown::channel();
        let (stop_trigger, stop) = Shutdown::channel();
        signal.fire();
        supervise_gateway(async { Ok(()) }, stop.clone(), |c| exited.store(c, std::sync::atomic::Ordering::SeqCst)).await;
        assert_eq!(exited.load(std::sync::atomic::Ordering::SeqCst), 1, "the signal alone is not a legitimate stop");
        exited.store(0, std::sync::atomic::Ordering::SeqCst);
        stop_trigger.fire();
        supervise_gateway(async { Ok(()) }, stop, |c| exited.store(c, std::sync::atomic::Ordering::SeqCst)).await;
        assert_eq!(exited.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// F1 follow-up: this only asserts the exact chain `serve` uses
    /// compiles and the configured durations are sane -- tonic's `Server`
    /// builder has no getters, so there is no way to assert the values
    /// took effect without actually driving traffic through a live
    /// connection (out of scope for a deterministic unit test; per the
    /// brief, no flaky timing test). What matters most here is what's
    /// absent: `.timeout(..)` is never called, since it would apply to
    /// channels' long-lived bidi streams too (see
    /// `GRPC_HTTP2_KEEPALIVE_INTERVAL`'s doc comment).
    #[test]
    fn grpc_server_builder_configures_keepalive_with_no_whole_request_timeout() {
        let _builder = Server::builder()
            .http2_keepalive_interval(Some(GRPC_HTTP2_KEEPALIVE_INTERVAL))
            .http2_keepalive_timeout(Some(GRPC_HTTP2_KEEPALIVE_TIMEOUT))
            .tcp_keepalive(Some(GRPC_TCP_KEEPALIVE));
        assert!(GRPC_HTTP2_KEEPALIVE_INTERVAL > std::time::Duration::ZERO);
        assert!(GRPC_HTTP2_KEEPALIVE_TIMEOUT > std::time::Duration::ZERO);
        assert!(GRPC_TCP_KEEPALIVE > std::time::Duration::ZERO);
    }
}
