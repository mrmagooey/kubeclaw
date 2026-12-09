//! `kubeclaw-flow-reader`: the per-node Hubble flow reader (see the library docs). Configuration is environment only
//! ([`kubeclaw_flow_reader::config`]).

use kubeclaw_flow_reader::attribution::{Attributor, KubePods};
use kubeclaw_flow_reader::config::Config;
use kubeclaw_flow_reader::intake::{attribute_and_forward, Intake, EMIT_QUEUE};
use kubeclaw_flow_reader::metrics::{self, Metrics};
use kubeclaw_flow_reader::post::{self, HttpSink};
use kubeclaw_flow_reader::{hubble, window::Aggregator};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// Events waiting for the poster.
const POST_QUEUE: usize = 1024;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cfg = Config::from_lookup(|k| std::env::var(k).ok())?;
    eprintln!(
        "kubeclaw-flow-reader: node {} namespace {} socket {} report {}",
        cfg.node_name,
        cfg.namespace,
        cfg.socket.display(),
        cfg.report_url
    );
    let metrics = Arc::new(Metrics::new());
    if let Some(addr) = cfg.metrics_bind {
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|e| anyhow::anyhow!("binding the metrics listener on {addr}: {e}"))?;
        let app = metrics::router(metrics.clone());
        tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, app).await {
                eprintln!("kubeclaw-flow-reader: metrics listener stopped: {e}");
            }
        });
    }

    let kube = kube::Client::try_default().await?;
    let attributor = Attributor::new(KubePods::new(kube, &cfg.namespace));
    let sink = HttpSink::new(cfg.report_url.clone(), cfg.token_path.clone())?;

    let (emit_tx, emit_rx) = mpsc::channel(EMIT_QUEUE);
    let (post_tx, post_rx) = mpsc::channel(POST_QUEUE);
    let intake = Arc::new(Intake::new(
        cfg.namespace.clone(),
        metrics.clone(),
        Aggregator::default(),
        emit_tx,
    ));

    let ticker = {
        let intake = intake.clone();
        async move {
            let mut t = tokio::time::interval(Duration::from_secs(1));
            loop {
                t.tick().await;
                intake.tick();
            }
        }
    };
    // Sustained dial failure ends the process (non-zero): see `hubble::Unreachable`. Overridable for tests and slow agents.
    let exit_after = match std::env::var("KUBECLAW_FLOW_READER_EXIT_AFTER_SECS") {
        Ok(v) => Duration::from_secs(
            v.trim()
                .parse::<u64>()
                .ok()
                .filter(|s| *s >= 1)
                .ok_or_else(|| anyhow::anyhow!("KUBECLAW_FLOW_READER_EXIT_AFTER_SECS must be a whole number of seconds >= 1"))?,
        ),
        Err(_) => hubble::EXIT_AFTER,
    };
    let stream = {
        let (intake, metrics) = (intake.clone(), metrics.clone());
        let (socket, namespace) = (cfg.socket.clone(), cfg.namespace.clone());
        async move {
            hubble::run(
                socket,
                namespace,
                &metrics,
                |f| intake.on_flow(&f),
                exit_after,
                std::future::pending(),
            )
            .await
        }
    };
    let attribute = {
        let metrics = metrics.clone();
        async move { attribute_and_forward(emit_rx, attributor, post_tx, &metrics).await }
    };
    let poster = {
        let metrics = metrics.clone();
        async move { post::run(post_rx, sink, &metrics, std::future::pending()).await }
    };
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    // Every task runs until the process ends; the first to finish (only a bug ends one) or a SIGTERM stops the others.
    tokio::select! {
        r = stream => {
            // Returned from main, which prints it once.
            if let Err(e) = r {
                return Err(e.into());
            }
        }
        () = ticker => {}
        () = attribute => {}
        () = poster => {}
        _ = term.recv() => eprintln!("kubeclaw-flow-reader: SIGTERM, exiting"),
        _ = tokio::signal::ctrl_c() => {}
    }
    Ok(())
}
