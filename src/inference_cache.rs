//! SI routine / inference cache mesh service (Phase 10 stub).
//!
//! When `RELAY_INFERENCE_CACHE=1`, the gateway records that the fleet should
//! share SI completions / tool plans / routine-template hits. Target shape:
//! Fastly-like edge HIT/MISS with **routine template keys + variable slots**
//! (see sibling `relay-os/docs/SI_ROUTINE_CACHE.md`). Storage and HTTP routes
//! land later; this module only exposes enablement + a no-op spawn hook.
//! Product language: SI (not "AI").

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

/// True when LAN SI routine / inference cache is requested.
pub fn enabled() -> bool {
    env_truthy("RELAY_INFERENCE_CACHE")
}

/// Log intent; no storage yet.
pub fn spawn() -> bool {
    if !enabled() {
        return false;
    }
    info!("inference_cache: enabled (stub — no store/routes yet; SI routine cache Phase 10)");
    true
}
