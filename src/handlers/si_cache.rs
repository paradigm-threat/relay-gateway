//! Peer HTTP for SI routine cache (M4–M5). Agent/user contract stays MCP-only
//! (`POST /api/mcp/clevos-os`). These routes are LAN mesh plumbing.

use axum::{
    extract::Query,
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::inference_cache::{self, store};

#[derive(Debug, Deserialize)]
pub struct LookupQuery {
    pub template_id: String,
    #[serde(default)]
    pub schema_version: Option<String>,
    /// Optional JSON object as a string (query-friendly).
    #[serde(default)]
    pub slots: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct EntryQuery {
    pub template_id: String,
}

/// `GET /api/si-cache?health=1` or bare health.
pub async fn get_si_cache_health() -> impl IntoResponse {
    let s = store();
    Json(json!({
        "ok": true,
        "cacheArmed": inference_cache::cache_armed(),
        "fleetArmed": inference_cache::enabled(),
        "seedCount": s.seed_count(),
        "seedOrigin": s.seed_origin(),
        "schemaVersion": s.schema_version(),
        "persistPath": s.persist_path_display(),
        "seedPath": inference_cache::seed_file_path()
            .map(|p| p.display().to_string()),
        "peers": inference_cache::peer_bases(),
        "stats": s.stats(),
    }))
}

/// Local-only lookup for peers (no further LAN hop).
pub async fn get_si_cache_lookup(Query(q): Query<LookupQuery>) -> impl IntoResponse {
    let slots: Value = q
        .slots
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_else(|| json!({}));
    if let Some(sv) = q.schema_version.as_deref() {
        if !sv.is_empty() && sv != store().schema_version() {
            return (
                StatusCode::OK,
                Json(json!({
                    "status": "MISS",
                    "reason": "schema_version_mismatch",
                    "expected": store().schema_version(),
                    "got": sv,
                })),
            );
        }
    }
    match store().lookup_local(&q.template_id, &slots) {
        Some(hit) => (StatusCode::OK, Json(hit)),
        None => (
            StatusCode::OK,
            Json(json!({ "status": "MISS", "template_id": q.template_id })),
        ),
    }
}

/// Export raw entry (placeholders intact) for warm-from-peers.
pub async fn get_si_cache_entry(Query(q): Query<EntryQuery>) -> impl IntoResponse {
    match store().export_entry(&q.template_id) {
        Some(entry) => (StatusCode::OK, Json(entry)),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "not_found", "template_id": q.template_id })),
        ),
    }
}

/// Accept a fleet/distro put from a peer.
pub async fn put_si_cache_entry(Json(body): Json<Value>) -> impl IntoResponse {
    match store().accept_peer_entry(&body) {
        Ok(v) => (StatusCode::OK, Json(v)),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))),
    }
}

#[derive(Debug, Deserialize)]
pub struct MeshHistoryQuery {
    #[serde(default)]
    pub limit: Option<usize>,
    /// Optional substring filter (case-insensitive) over event text / account.
    #[serde(default)]
    pub q: Option<String>,
}

/// `GET /api/si-cache/mesh-history` — recent fleet IRC mesh events for Chat /
/// console prefer-local (before remote backends). Empty when mesh hub is down.
pub async fn get_si_cache_mesh_history(Query(q): Query<MeshHistoryQuery>) -> impl IntoResponse {
    Json(crate::irc_mesh::mesh_history_for_si(
        q.limit.unwrap_or(50),
        q.q.as_deref(),
    ))
}

/// `GET /api/si-cache/channel-history` — Phase 10 channel-mirrors stub.
/// Same-host Ergo CHATHISTORY / in-process mesh events; no second laptop required.
/// Alias shape of mesh-history plus `kind: "channel_history"` for SI consumers.
pub async fn get_si_cache_channel_history(Query(q): Query<MeshHistoryQuery>) -> impl IntoResponse {
    let mut body = crate::irc_mesh::mesh_history_for_si(q.limit.unwrap_or(50), q.q.as_deref());
    if let Some(obj) = body.as_object_mut() {
        obj.insert("kind".into(), json!("channel_history"));
        obj.insert(
            "note".into(),
            json!("Same-host / local Ergo history stub; multi-VM still needs host-only/bridged NIC"),
        );
    }
    Json(body)
}
