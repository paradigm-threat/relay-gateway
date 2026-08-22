use std::collections::HashMap;
use std::sync::OnceLock;

use anyhow::Result;
use axum::{
    body::Bytes,
    extract::{Path as AxPath, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use git2::{ObjectType, Oid, Repository, Signature};
use thiserror::Error;
use tracing::{debug, error};

use crate::{git, helpers, types::AppState};
use git::{enforce_publish_origin_fence, enforce_unsigned_http_allowed};

/// One in-flight HTTP ledger write (PUT) per process.
static WRITE_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

fn if_match_sha(headers: &axum::http::HeaderMap) -> Option<String> {
    headers
        .get(axum::http::header::IF_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().trim_matches('"').trim().to_string())
        .filter(|s| !s.is_empty() && s != "*")
}

fn spawn_mesh_after_http_write(repo: &git2::Repository, repo_name: &str, branch: &str, new_sha: &str) {
    if let Some(cfg) = git::read_relay_config(repo, new_sha) {
        let slug = crate::notify::normalize_repo_slug(repo_name);
        crate::peer_notify::spawn_notify_after_push(
            slug,
            branch.to_string(),
            new_sha.to_string(),
            cfg,
        );
    }
}

/// Handle PUT writes into a repo branch and commit changes.
pub async fn put_file(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    AxPath(path): AxPath<String>,
    _query: Option<Query<HashMap<String, String>>>,
    body: Bytes,
) -> impl IntoResponse {
    let decoded = helpers::url_decode(&path).decode_utf8_lossy().to_string();
    let route = match helpers::resolve_host_route(
        &state,
        state.node_fqdn.as_deref(),
        &headers,
    ) {
        Ok(r) => r,
        Err(e) => {
            return (
                e.status(),
                Json(serde_json::json!({"error": e.message()})),
            )
                .into_response();
        }
    };
    let repo_name = route.repo.clone();
    let branch = helpers::branch_for_route(&headers, &state, &route);
    let lock = WRITE_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
    let _guard = lock.lock().await;
    let if_match = if_match_sha(&headers);
    match write_file_to_repo_if_match(&state, &repo_name, &branch, &decoded, &body, if_match.as_deref())
    {
        Ok((commit, branch)) => {
            Json(serde_json::json!({"commit": commit, "branch": branch, "path": decoded}))
                .into_response()
        }
        Err(e) => {
            error!(?e, "write error");
            let msg = e.to_string();
            if msg.contains("publish_origin") {
                (StatusCode::FORBIDDEN, msg).into_response()
            } else if msg.contains("if-match conflict") {
                (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({"error": msg})),
                )
                    .into_response()
            } else if msg.contains("rejected by") || msg.contains("validation failed") {
                (StatusCode::BAD_REQUEST, msg).into_response()
            } else {
                (StatusCode::INTERNAL_SERVER_ERROR, msg).into_response()
            }
        }
    }
}

/// Handle DELETE operations against repo files.
pub async fn delete_file(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    AxPath(path): AxPath<String>,
    _query: Option<Query<HashMap<String, String>>>,
) -> impl IntoResponse {
    let decoded = helpers::url_decode(&path).decode_utf8_lossy().to_string();
    let route = match helpers::resolve_host_route(&state, state.node_fqdn.as_deref(), &headers)
    {
        Ok(r) => r,
        Err(e) => return e.status().into_response(),
    };
    let repo_name = route.repo.clone();
    let branch = helpers::branch_for_route(&headers, &state, &route);
    match delete_file_in_repo(&state, &repo_name, &branch, &decoded) {
        Ok((commit, branch)) => {
            Json(serde_json::json!({"commit": commit, "branch": branch, "path": decoded}))
                .into_response()
        }
        Err(RepoEditError::NotFound) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            error!(?e, "delete error");
            let msg = e.to_string();
            if msg.contains("publish_origin") {
                (StatusCode::FORBIDDEN, msg).into_response()
            } else {
                (StatusCode::INTERNAL_SERVER_ERROR, msg).into_response()
            }
        }
    }
}

#[derive(Debug, Error)]
pub enum RepoEditError {
    #[error("not found")]
    NotFound,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

pub fn write_file_to_repo_if_match(
    state: &AppState,
    repo_name: &str,
    branch: &str,
    path: &str,
    content: &[u8],
    if_match: Option<&str>,
) -> Result<(String, String)> {
    let repo = match git::open_repo_for_state(state, repo_name) {
        Some(r) => r,
        None => {
            return Err(anyhow::anyhow!("Repository not found"));
        }
    };
    let git_lock = git::branch_operation_mutex(repo.path().to_path_buf(), branch.to_string());
    let _git_guard = git_lock.lock().unwrap_or_else(|e| e.into_inner());
    enforce_publish_origin_fence(repo.path(), state.node_fqdn.as_deref())
        .map_err(|e| anyhow::anyhow!(e))?;
    let refname = format!("refs/heads/{}", branch);
    let sig = Signature::now("relay", "relay@local")?;

    // Current tree (or empty)
    let (parent_commit, base_tree) = match repo.find_reference(&refname) {
        Ok(r) => {
            let c = r.peel_to_commit()?;
            let t = c.tree()?;
            (Some(c), t)
        }
        Err(_) => {
            // new branch
            let tb = repo.treebuilder(None)?;
            let oid = tb.write()?;
            let t = repo.find_tree(oid)?;
            (None, t)
        }
    };

    if let Some(ref p) = parent_commit {
        enforce_unsigned_http_allowed(
            &repo.path().to_path_buf(),
            branch,
            Some(&p.id().to_string()),
        )
        .map_err(|e| anyhow::anyhow!(e))?;
    } else {
        anyhow::bail!(
            "HTTP PUT cannot create the first commit on an empty branch; push .relay.yaml via git first"
        );
    }

    if let Some(expected) = if_match {
        let actual = parent_commit
            .as_ref()
            .map(|c| c.id().to_string())
            .unwrap_or_default();
        if !actual.eq_ignore_ascii_case(expected.trim()) {
            anyhow::bail!("if-match conflict: current {actual} expected {expected}");
        }
    }

    // Write blob
    let blob_oid = repo.blob(content)?;

    // Track changed files for the hook context
    let mut files = std::collections::HashMap::new();
    files.insert(path.to_string(), base64::encode(content));

    // Server no longer validates meta files; validation is delegated to repo pre-commit script

    // Update tree recursively for the path
    let mut components: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if components.is_empty() {
        anyhow::bail!("empty path");
    }
    let filename = components.pop().unwrap().to_string();

    // Helper to descend and produce updated subtree oid
    fn upsert_path(
        repo: &Repository,
        tree: &git2::Tree,
        comps: &[&str],
        filename: &str,
        blob_oid: Oid,
    ) -> anyhow::Result<Oid> {
        let mut tb = repo.treebuilder(Some(tree))?;
        if comps.is_empty() {
            // Insert file at this level
            tb.insert(&filename, blob_oid, 0o100644)?;
            return Ok(tb.write()?);
        }
        let head = comps[0];
        // Find or create subtree for head
        let subtree_oid = match tree.get_name(head) {
            Some(entry) if entry.kind() == Some(ObjectType::Tree) => entry.id(),
            _ => {
                // create empty subtree
                let empty = repo.treebuilder(None)?;
                empty.write()?
            }
        };
        let subtree = repo.find_tree(subtree_oid)?;
        let new_sub_oid = upsert_path(repo, &subtree, &comps[1..], filename, blob_oid)?;
        tb.insert(head, new_sub_oid, 0o040000)?;
        Ok(tb.write()?)
    }

    let new_tree_oid = upsert_path(&repo, &base_tree, &components, &filename, blob_oid)?;
    let new_tree = repo.find_tree(new_tree_oid)?;

    // Create commit object without updating ref yet
    let msg = format!("PUT {}", path);
    let commit_oid = if let Some(parent) = &parent_commit {
        repo.commit(None, &sig, &sig, &msg, &new_tree, &[parent])?
    } else {
        repo.commit(None, &sig, &sig, &msg, &new_tree, &[])?
    };

    debug!(%commit_oid, %branch, path = %path, "created commit candidate");

    // Run repo pre-commit scripts via unified hook logic
    {
        let ctx = git::HookContext {
            repo_path: repo.path().to_path_buf(),
            old_commit: parent_commit
                .as_ref()
                .map(|c| c.id().to_string())
                .unwrap_or_else(|| String::from("0000000000000000000000000000000000000000")),
            new_commit: commit_oid.to_string(),
            refname: refname.clone(),
            branch: branch.to_string(),
            files: files.clone(),
            is_verified: true,
        };

        match git::execute_repo_hook(&ctx, "pre-commit") {
            Ok(false) => anyhow::bail!("pre-commit hook rejected the change"),
            Err(e) => anyhow::bail!("pre-commit hook error: {}", e),
            Ok(true) => {} // Success
        }
    }

    // Update ref to new commit
    match repo.find_reference(&refname) {
        Ok(mut r) => {
            r.set_target(commit_oid, &msg)?;
        }
        Err(_) => {
            repo.reference(&refname, commit_oid, true, &msg)?;
        }
    }

    // Trigger post-receive hooks (like Auto-Push)
    {
        let ctx = git::HookContext {
            repo_path: repo.path().to_path_buf(),
            old_commit: parent_commit
                .as_ref()
                .map(|c| c.id().to_string())
                .unwrap_or_else(|| String::from("0000000000000000000000000000000000000000")),
            new_commit: commit_oid.to_string(),
            refname: refname.clone(),
            branch: branch.to_string(),
            files: files.clone(),
            is_verified: true,
        };
        // This is usually async in a real post-receive, but for PUT we can just execute or spawn
        let _ = git::execute_repo_hook(&ctx, "post-receive");
        git::spawn_ensure_indexed(
            repo.path().to_path_buf(),
            branch.to_string(),
            ctx.old_commit.clone(),
            commit_oid.to_string(),
        );
        spawn_mesh_after_http_write(&repo, repo_name, branch, &commit_oid.to_string());
    }

    Ok((commit_oid.to_string(), branch.to_string()))
}

/// Unconditional PUT (no If-Match). Kept so `POST /api/vote` on this branch still compiles.
pub fn write_file_to_repo(
    state: &AppState,
    repo_name: &str,
    branch: &str,
    path: &str,
    content: &[u8],
) -> Result<(String, String)> {
    write_file_to_repo_if_match(state, repo_name, branch, path, content, None)
}

pub fn delete_file_in_repo(
    state: &AppState,
    repo_name: &str,
    branch: &str,
    path: &str,
) -> Result<(String, String), RepoEditError> {
    let repo = git::open_repo_for_state(state, repo_name).ok_or(RepoEditError::NotFound)?;
    enforce_publish_origin_fence(repo.path(), state.node_fqdn.as_deref())
        .map_err(|e| RepoEditError::Other(anyhow::anyhow!(e)))?;
    let refname = format!("refs/heads/{}", branch);
    let sig = Signature::now("relay", "relay@local").map_err(|e| RepoEditError::Other(e.into()))?;
    let (parent_commit, base_tree) = match repo.find_reference(&refname) {
        Ok(r) => {
            let c = r
                .peel_to_commit()
                .map_err(|e| RepoEditError::Other(e.into()))?;
            let t = c.tree().map_err(|e| RepoEditError::Other(e.into()))?;
            (Some(c), t)
        }
        Err(_) => return Err(RepoEditError::NotFound),
    };

    enforce_unsigned_http_allowed(
        &repo.path().to_path_buf(),
        branch,
        Some(
            &parent_commit
                .as_ref()
                .expect("branch exists")
                .id()
                .to_string(),
        ),
    )
    .map_err(|e| RepoEditError::Other(anyhow::anyhow!(e)))?;

    // Recursively remove path
    fn remove_path(
        repo: &Repository,
        tree: &git2::Tree,
        comps: &[&str],
        filename: &str,
    ) -> anyhow::Result<Option<Oid>> {
        let mut tb = repo.treebuilder(Some(tree))?;
        if comps.is_empty() {
            // remove file
            if tb.remove(filename).is_err() {
                return Ok(None);
            }
            return Ok(Some(tb.write()?));
        }
        let head = comps[0];
        let entry = match tree.get_name(head) {
            Some(e) => e,
            None => return Ok(None),
        };
        if entry.kind() != Some(ObjectType::Tree) {
            return Ok(None);
        }
        let subtree = repo.find_tree(entry.id())?;
        if let Some(new_sub_oid) = remove_path(repo, &subtree, &comps[1..], filename)? {
            let mut tb2 = repo.treebuilder(Some(tree))?;
            tb2.insert(head, new_sub_oid, 0o040000)?;
            return Ok(Some(tb2.write()?));
        }
        Ok(None)
    }

    let mut comps: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if comps.is_empty() {
        return Err(RepoEditError::NotFound);
    }
    let filename = comps.pop().unwrap().to_string();
    let new_oid_opt =
        remove_path(&repo, &base_tree, &comps, &filename).map_err(|e| RepoEditError::Other(e))?;
    let new_oid = match new_oid_opt {
        Some(oid) => oid,
        None => return Err(RepoEditError::NotFound),
    };
    let new_tree = repo
        .find_tree(new_oid)
        .map_err(|e| RepoEditError::Other(e.into()))?;
    let msg = format!("DELETE {}", path);
    let commit_oid = if let Some(ref parent) = parent_commit {
        repo.commit(Some(&refname), &sig, &sig, &msg, &new_tree, &[parent])
            .map_err(|e| RepoEditError::Other(e.into()))?
    } else {
        repo.commit(Some(&refname), &sig, &sig, &msg, &new_tree, &[])
            .map_err(|e| RepoEditError::Other(e.into()))?
    };
    let old_commit = parent_commit
        .as_ref()
        .map(|c| c.id().to_string())
        .unwrap_or_else(|| String::from("0000000000000000000000000000000000000000"));
    git::spawn_ensure_indexed(
        repo.path().to_path_buf(),
        branch.to_string(),
        old_commit,
        commit_oid.to_string(),
    );
    spawn_mesh_after_http_write(&repo, repo_name, branch, &commit_oid.to_string());
    Ok((commit_oid.to_string(), branch.to_string()))
}

#[cfg(test)]
mod tests {
    use super::if_match_sha;
    use axum::http::{header::IF_MATCH, HeaderMap, HeaderValue};

    #[test]
    fn if_match_sha_strips_quotes_and_star() {
        let mut headers = HeaderMap::new();
        headers.insert(IF_MATCH, HeaderValue::from_static("\"abcDEF\""));
        assert_eq!(if_match_sha(&headers).as_deref(), Some("abcDEF"));

        let mut star = HeaderMap::new();
        star.insert(IF_MATCH, HeaderValue::from_static("*"));
        assert_eq!(if_match_sha(&star), None);
    }
}
