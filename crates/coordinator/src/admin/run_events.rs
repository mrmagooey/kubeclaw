//! stub
use std::time::Duration;
use super::access::AdminRoutes;
pub(crate) const POLL: Duration = Duration::from_millis(500);
pub(crate) fn routes() -> AdminRoutes { AdminRoutes::new() }
pub(crate) fn stream_routes() -> AdminRoutes { AdminRoutes::new() }
