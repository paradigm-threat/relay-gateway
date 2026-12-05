//! AI inference cache mesh service (Phase 10 stub).
//!
//! When `RELAY_INFERENCE_CACHE=1`, the gateway records that the fleet should
//! share SI completions / embeddings / tool results. Storage and HTTP routes
//! land later; this module only exposes enablement + a no-op spawn hook.

use tracing::info;

fn env_truthy(key: &str) -> bool {
    matches!(
        std::env::var(key)
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// True when LAN AI inference cache is requested.
pub fn enabled() -> bool {
    env_truthy("RELAY_INFERENCE_CACHE")
}

/// Log intent; no storage yet.
pub fn spawn() -> bool {
    if !enabled() {
        return false;
    }
    info!("inference_cache: enabled (stub — no store/routes yet; SI fleet Phase 10)");
    true
}
