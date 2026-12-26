//! Runs the cases of one area against one plane.

use std::panic::AssertUnwindSafe;
use std::time::Duration;

use futures_util::future::BoxFuture;
use futures_util::FutureExt;

use crate::allowlist::{divergence, DIVERGENCES};
use crate::plane::DataPlane;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Area {
    Path,
    Public,
    Dynamic,
    Connect,
    WebSocket,
    Errors,
    Headers,
    Observability,
    /// The task target scope and catalog request rules on every route.
    Scope,
    /// Scope cases that count connections to a second local address (ignored by default: they need one).
    ScopeSecondAddress,
    /// Cases only the Envoy plane can be asked (Envoy-only security cases and pins).
    Envoy,
}

pub enum Scope {
    All,
    Only(&'static [&'static str]),
}

pub type CaseFn = for<'a> fn(&'a dyn DataPlane) -> BoxFuture<'a, ()>;

pub struct Case {
    pub name: &'static str,
    pub area: Area,
    pub scope: Scope,
    pub run: CaseFn,
}

#[derive(Default, Debug)]
pub struct Report {
    pub passed: Vec<&'static str>,
    pub skipped: Vec<(&'static str, &'static str)>,
    pub failed: Vec<(&'static str, String)>,
}

const CASE_TIMEOUT: Duration = Duration::from_secs(120);

fn panic_message(p: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "case panicked".to_string()
    }
}

/// Runs the area's cases sequentially.
pub async fn run_area(plane: &dyn DataPlane, area: Area) -> Report {
    let mut report = Report::default();
    for case in crate::cases::all().into_iter().filter(|c| c.area == area) {
        if let Scope::Only(planes) = case.scope {
            if !planes.contains(&plane.name()) {
                continue;
            }
        }
        if let Some(d) = divergence(DIVERGENCES, plane.name(), case.name) {
            report.skipped.push((case.name, d.reason));
            continue;
        }
        let run = AssertUnwindSafe((case.run)(plane)).catch_unwind();
        match tokio::time::timeout(CASE_TIMEOUT, run).await {
            Ok(Ok(())) => report.passed.push(case.name),
            Ok(Err(p)) => report.failed.push((case.name, panic_message(p))),
            Err(_) => report
                .failed
                .push((case.name, "case timed out after 120 s".to_string())),
        }
    }
    report
}
