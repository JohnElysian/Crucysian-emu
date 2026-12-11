//! The configuration's `[limits]` for this process, set once when the host starts.
//! Parts of the server that are built far from the host (caches, the web service)
//! read their capacity here; until the host sets it (tests), the defaults apply.
use crucysian_tools::{DEFAULT_MAX_SESSIONS, ServerLimits};
use std::sync::OnceLock;

static CONFIGURED: OnceLock<(ServerLimits, usize)> = OnceLock::new();

/// Record this process's limits and player cap. Later calls change nothing.
pub fn configure(limits: ServerLimits, max_sessions: usize) {
    let _ = CONFIGURED.set((limits, max_sessions));
}
/// The limits and player cap in force.
pub fn current() -> &'static (ServerLimits, usize) {
    CONFIGURED.get_or_init(|| (ServerLimits::default(), DEFAULT_MAX_SESSIONS))
}
