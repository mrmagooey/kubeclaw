//! `kubeclaw-exec serve`: the main process of a long-lived warm sandbox pod.
//!
//! Processes started through `pods/exec` have a parent outside the PID namespace, so the only processes
//! whose parent is this one are escaped leftovers (daemonized or double-forked descendants). Each second
//! they are SIGKILLed and reaped. SIGTERM/SIGINT end the loop after a final sweep.

use crate::run;
use std::io::Write;
use std::process::ExitCode;
use std::time::{Duration, Instant};

const SWEEP_EVERY: Duration = Duration::from_secs(1);
const TICK: Duration = Duration::from_millis(50);

/// One round: kill everything adopted, then reap everything that has exited.
pub fn step() {
    run::kill_adopted();
    run::reap_all();
}

/// Sweep every `every` (the first sweep comes one interval after start: nothing is orphaned at pod
/// start), checking `stop` every `tick` (so a stop is prompt); one last sweep on stop.
pub fn serve_loop(every: Duration, tick: Duration, mut stop: impl FnMut() -> bool) {
    let mut last = Instant::now();
    while !stop() {
        std::thread::sleep(tick);
        if last.elapsed() >= every {
            step();
            last = Instant::now();
        }
    }
    step();
}

pub fn main() -> ExitCode {
    run::harden();
    let pid = std::process::id();
    // install_handlers also makes a non-PID-1 process a subreaper, so the loop works outside a container.
    run::install_handlers();
    // A broken stderr must not kill PID 1.
    let role = if pid == 1 {
        "PID 1"
    } else {
        "not PID 1: acting as subreaper"
    };
    let _ = writeln!(std::io::stderr(), "kubeclaw-exec serve: pid {pid} ({role})");
    // SIGHUP is not a stop request for a long-lived pod.
    serve_loop(SWEEP_EVERY, TICK, run::stop_requested);
    ExitCode::SUCCESS
}
