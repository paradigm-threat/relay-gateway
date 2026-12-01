//! Same-origin PWA corpus packs built from `relay-ssr-cache` after bake.
//!
//! Layout on disk (publisher / any node that has refreshed packs):
//!   ${RELAY_OFFLINE_PACK_ROOT:-$INSTALL/state/offline-packs}/<host>/
//!     ssr-corpus.tar.gz
//!     ssr-pack-manifest.json
//!
//! Parked Host GETs (same-origin; tip files used when state pack is missing):
//!   /offline/ssr-corpus.tar.gz
//!   /offline/ssr-pack-manifest.json
//!   /offline/corpus-md.tar.gz
//!   /offline/md-pack-manifest.json
//!   /offline/photo-pack-manifest.json
//!   /offline/timeline-md.tar.gz
//!   /offline/timeline-pack-manifest.json

use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use std::path::{Path, PathBuf};

use crate::catalog_policy::{self, CatalogRepoRecord};
use crate::types::AppState;

fn offline_pack_root() -> PathBuf {
    if let Ok(p) = std::env::var("RELAY_OFFLINE_PACK_ROOT") {
        let t = p.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    let root = std::env::var("RELAY_INSTALL_ROOT").unwrap_or_else(|_| "/opt/relay".into());
    Path::new(&root).join("state/offline-packs")
}

fn catalog_record(repo_name: &str) -> Option<CatalogRepoRecord> {
    let path = catalog_policy::catalog_path_from_env()?;
    let index = catalog_policy::try_load_catalog_index(&path)?;
    catalog_policy::catalog_record_for_slug(&index, repo_name).cloned()
}

/// Host folder under the pack root — apex from ssrCache.prefix basename.
fn pack_host_for_repo(repo_name: &str) -> Option<String> {
    let rec = catalog_record(repo_name)?;
    let spec = rec.ssr_cache_spec()?;
    let prefix = spec.prefix.as_deref()?.trim().trim_matches('/');
    if prefix.is_empty() {
        return None;
    }
    Some(prefix.rsplit('/').next()?.to_string())
}

fn is_safe_rel(name: &str) -> bool {
    !name.is_empty()
        && !name.contains("..")
        && !name.contains('/')
        && !name.contains('\\')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
}

/// True when this GET should be answered from the offline pack store.
pub fn is_offline_ssr_pack_path(rel: &str) -> bool {
    let r = rel.trim_start_matches('/');
    matches!(
        r,
        "offline/ssr-corpus.tar.gz"
            | "offline/ssr-pack-manifest.json"
            | "offline/corpus-md.tar.gz"
            | "offline/md-pack-manifest.json"
            | "offline/photo-pack-manifest.json"
            | "offline/timeline-md.tar.gz"
            | "offline/timeline-pack-manifest.json"
    )
}

fn content_type_for(file_name: &str) -> &'static str {
    if file_name.ends_with(".json") {
        "application/json; charset=utf-8"
    } else if file_name.ends_with(".tar.gz") || file_name.ends_with(".tgz") {
        "application/gzip"
    } else {
        "application/octet-stream"
    }
}

/// Serve a prebuilt pack file for a parked content repo, or `None` if missing.
pub fn try_serve_offline_ssr_pack(
    _state: &AppState,
    repo_name: &str,
    rel: &str,
) -> Option<Response> {
    if !is_offline_ssr_pack_path(rel) {
        return None;
    }
    let host = pack_host_for_repo(repo_name)?;
    if !is_safe_rel(&host) {
        return None;
    }
    let file_name = rel.trim_start_matches('/').rsplit('/').next()?;
    if !is_safe_rel(file_name) {
        return None;
    }
    let path = offline_pack_root().join(&host).join(file_name);
    let bytes = std::fs::read(&path).ok()?;
    let mut resp = (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type_for(file_name).to_string()),
            (header::CACHE_CONTROL, "no-cache".to_string()),
            (
                header::CONTENT_LENGTH,
                bytes.len().to_string(),
            ),
        ],
        bytes,
    )
        .into_response();
    if let Ok(hv) = HeaderValue::from_str(&host) {
        resp.headers_mut().insert("x-relay-offline-pack-host", hv);
    }
    Some(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_match() {
        assert!(is_offline_ssr_pack_path("offline/ssr-corpus.tar.gz"));
        assert!(is_offline_ssr_pack_path("/offline/ssr-pack-manifest.json"));
        assert!(is_offline_ssr_pack_path("offline/corpus-md.tar.gz"));
        assert!(is_offline_ssr_pack_path("offline/photo-pack-manifest.json"));
        assert!(is_offline_ssr_pack_path("offline/timeline-md.tar.gz"));
        assert!(!is_offline_ssr_pack_path("offline/other.tar.gz"));
        assert!(!is_offline_ssr_pack_path("sw.js"));
    }

    #[test]
    fn safe_rel() {
        assert!(is_safe_rel("paradigmthreat.net"));
        assert!(is_safe_rel("ssr-corpus.tar.gz"));
        assert!(!is_safe_rel("../x"));
        assert!(!is_safe_rel("a/b"));
    }
}
