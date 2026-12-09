//! The glue between the stream and the poster: every flow is selected and aggregated synchronously (`Intake`), the resulting
//! emits are attributed and turned into events by [`attribute_and_forward`].

use crate::attribution::{Attributor, PodSource};
use crate::hubble::Flow;
use crate::metrics::Metrics;
use crate::post::Event;
use crate::select::select;
use crate::window::{Aggregator, Emit};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio::time::Instant;

/// Emits waiting for attribution.
pub const EMIT_QUEUE: usize = 1024;

pub struct Intake {
    namespace: String,
    metrics: Arc<Metrics>,
    agg: Mutex<Aggregator>,
    out: mpsc::Sender<Emit>,
}

impl Intake {
    pub fn new(
        namespace: String,
        metrics: Arc<Metrics>,
        agg: Aggregator,
        out: mpsc::Sender<Emit>,
    ) -> Intake {
        Intake {
            namespace,
            metrics,
            agg: Mutex::new(agg),
            out,
        }
    }

    /// One flow off the stream.
    pub fn on_flow(&self, flow: &Flow) {
        match select(flow, &self.namespace) {
            Err(ignore) => self.metrics.flow(ignore.as_str()),
            Ok(denied) => {
                self.metrics.flow("selected");
                let emits = self
                    .agg
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .observe(Instant::now(), denied);
                self.forward(emits);
            }
        }
    }

    /// Closes the window when it is over (call about once a second).
    pub fn tick(&self) {
        let emits = self
            .agg
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tick(Instant::now());
        self.forward(emits);
    }

    fn forward(&self, emits: Vec<Emit>) {
        let (over_cap, full) = self
            .agg
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_dropped();
        self.metrics.dropped("cap", over_cap);
        self.metrics.dropped("window_full", full);
        for e in emits {
            if self.out.try_send(e).is_err() {
                self.metrics.dropped("queue", 1);
            }
        }
    }
}

/// Attributes each emit to its workload and queues the event for the poster; a full post queue drops the event and counts it.
pub async fn attribute_and_forward<S: PodSource>(
    mut rx: mpsc::Receiver<Emit>,
    mut attributor: Attributor<S>,
    out: mpsc::Sender<Event>,
    metrics: &Metrics,
) {
    while let Some(e) = rx.recv().await {
        let workload = attributor.workload(&e.pod).await;
        if out
            .try_send(Event::new(e.dest, workload, e.at, e.count))
            .is_err()
        {
            metrics.dropped("queue", 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attribution::PodMeta;
    use crate::select::fixtures::dropped;
    use async_trait::async_trait;

    struct OnePod;

    #[async_trait]
    impl PodSource for OnePod {
        async fn get(&self, name: &str) -> Result<Option<PodMeta>, String> {
            Ok((name == "tool-1").then(|| PodMeta {
                annotations: [(
                    "kubeclaw.io/job-id".to_string(),
                    "6f2c1d9e-3b1a-4c55-9a52-0d1e2f3a4b5c".to_string(),
                )]
                .into(),
                labels: Default::default(),
            }))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn flows_are_counted_by_kind_and_selected_drops_become_attributed_events() {
        let metrics = Arc::new(Metrics::new());
        let (etx, erx) = mpsc::channel(EMIT_QUEUE);
        let intake = Intake::new(
            "kubeclaw".into(),
            metrics.clone(),
            Aggregator::default(),
            etx,
        );
        intake.on_flow(&dropped("kubeclaw", "tool-1", "10.96.0.12", 9003));
        intake.on_flow(&dropped("kubeclaw", "tool-1", "10.96.0.12", 9003));
        intake.on_flow(&dropped("kubeclaw", "unknown-pod", "10.96.0.12", 80));
        intake.on_flow(&dropped("other", "tool-1", "10.96.0.12", 9003));
        assert_eq!(metrics.flows_value("selected"), 3);
        assert_eq!(metrics.flows_value("other_namespace"), 1);
        tokio::time::sleep(crate::window::WINDOW).await;
        intake.tick();
        drop(intake);
        let (ptx, mut prx) = mpsc::channel(16);
        attribute_and_forward(erx, Attributor::new(OnePod), ptx, &metrics).await;
        let mut got = Vec::new();
        while let Some(e) = prx.recv().await {
            got.push((e.dest, e.workload, e.count));
        }
        let id = Some("6f2c1d9e-3b1a-4c55-9a52-0d1e2f3a4b5c".to_string());
        assert_eq!(
            got,
            [
                ("10.96.0.12:9003".to_string(), id.clone(), 1),
                ("10.96.0.12:80".to_string(), None, 1),
                ("10.96.0.12:9003".to_string(), id, 1),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_queue_drops_and_counts() {
        let metrics = Arc::new(Metrics::new());
        let (etx, _erx) = mpsc::channel(1);
        let intake = Intake::new(
            "kubeclaw".into(),
            metrics.clone(),
            Aggregator::default(),
            etx,
        );
        for i in 0..3 {
            intake.on_flow(&dropped("kubeclaw", "p", "10.0.0.1", 1000 + i));
        }
        assert_eq!(metrics.dropped_value("queue"), 2);
    }
}
