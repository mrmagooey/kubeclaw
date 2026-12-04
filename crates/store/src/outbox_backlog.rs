//! The shared result of every outbox module's `backlog()` (the runtime-visibility outbox gauges).

/// One outbox table's undelivered backlog, as the worker itself defines "still to deliver".
#[derive(Debug, Clone, PartialEq)]
pub struct Backlog {
    /// Rows not delivered and not given up. A row currently leased or claimed still counts.
    pub pending: i64,
    /// Age in seconds of the oldest pending row, from its creation/enqueue timestamp; `None` when nothing is pending.
    pub oldest_age_secs: Option<f64>,
    /// Rows in the terminal give-up state; `None` for a table that has no such state.
    pub gave_up: Option<i64>,
}
