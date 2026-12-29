use std::collections::HashMap;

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

/// Handle PUT writes into a repo branch and commit changes.
pub async fn put_file(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    AxPath(path): AxPath<String>,
    _query: Option<Query<HashMap<String, String>>>,
    body: Bytes,
) -> impl IntoResponse {
    let decoded = helpers::url_decode(&path).decode_utf8_lossy().to_string();
    let repo_name = match helpers::repo_from_host_or_default(
        &state,
        state.node_fqdn.as_deref(),
        &headers,
    ) {
        Some(r) => r,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "Repository not resolved from Host (use {repo}.{RELAY_PUBLIC_HOSTNAME})"})),
            )
                .into_response();
        }
    };
    let branch = helpers::branch_for_request(&headers, &state, Some(repo_name.as_str()));
    match write_file_to_repo(&state, &repo_name, &branch, &decoded, &body) {
        Ok((commit, branch)) => {
            Json(serde_json::json!({"commit": commit, "branch": branch, "path": decoded}))
                .into_response()
        }
        Err(e) => {
            error!(?e, "write error");
            let msg = e.to_string();
            if msg.contains("publish_origin") {
                (StatusCode::FORBIDDEN, msg).into_response()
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
    let repo_name =
        match helpers::repo_from_host_or_default(&state, state.node_fqdn.as_deref(), &headers) {
            Some(r) => r,
            None => return StatusCode::NOT_FOUND.into_response(),
        };
    let branch = helpers::branch_for_request(&headers, &state, Some(repo_name.as_str()));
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

pub fn write_file_to_repo(
    state: &AppState,
    repo_name: &str,
    branch: &str,
    path: &str,
    content: &[u8],
) -> Result<(String, String)> {
    let repo = match git::open_repo_for_state(state, repo_name) {
        Some(r) => r,
        None => {
            return Err(anyhow::anyhow!("Repository not found"));
        }
    };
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
        // Always warm SearchStore after accepted tip (CS post-receive alone does not).
        git::ensure_indexed_with_retries(&ctx, 3).map_err(|e| {
            RepoEditError::Other(anyhow::anyhow!("SearchStore index failed after PUT: {e}"))
        })?;
    }

    Ok((commit_oid.to_string(), branch.to_string()))
}

/// One path edit in a multi-file commit: `content: None` deletes the path.
#[derive(Debug, Clone)]
pub struct FileChange {
    pub path: String,
    pub content: Option<Vec<u8>>,
}

type TreeEdit = (Vec<String>, Option<Oid>);

/// Apply edits under `base`; returns the new tree oid and whether it ended up empty.
fn apply_tree_edits(
    repo: &Repository,
    base: Option<&git2::Tree>,
    edits: &[TreeEdit],
) -> anyhow::Result<(Oid, bool)> {
    let mut tb = repo.treebuilder(base)?;
    let mut groups: std::collections::BTreeMap<String, Vec<TreeEdit>> = Default::default();
    for (comps, blob) in edits {
        if comps.len() == 1 {
            match blob {
                Some(oid) => {
                    tb.insert(&comps[0], *oid, 0o100644)?;
                }
                None => {
                    let _ = tb.remove(&comps[0]);
                }
            }
        } else {
            groups
                .entry(comps[0].clone())
                .or_default()
                .push((comps[1..].to_vec(), *blob));
        }
    }
    for (head, sub_edits) in groups {
        let sub_base = base
            .and_then(|t| t.get_name(&head))
            .filter(|e| e.kind() == Some(ObjectType::Tree))
            .and_then(|e| repo.find_tree(e.id()).ok());
        let (oid, empty) = apply_tree_edits(repo, sub_base.as_ref(), &sub_edits)?;
        if empty {
            let _ = tb.remove(&head);
        } else {
            tb.insert(&head, oid, 0o040000)?;
        }
    }
    let empty = tb.len() == 0;
    Ok((tb.write()?, empty))
}

fn safe_commit_path(path: &str) -> anyhow::Result<Vec<String>> {
    let comps: Vec<String> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();
    if comps.is_empty() || comps.iter().any(|c| c == ".." || c == "." || c.contains('\0')) {
        anyhow::bail!("invalid path: {path}");
    }
    Ok(comps)
}

/// Commit many file edits as ONE commit on `branch`, running the repo's pre-commit hook on the
/// changed files, then post-receive and SearchStore indexing. Used by MCP write tools.
pub fn write_files_to_repo(
    state: &AppState,
    repo_name: &str,
    branch: &str,
    changes: &[FileChange],
    message: &str,
) -> Result<(String, String)> {
    write_files_to_repo_as(state, repo_name, branch, changes, message, None)
}

/// Like [`write_files_to_repo`], with the commit authored by the authenticated `account` (the committer stays
/// `relay`). `None` keeps the legacy `relay` author.
pub fn write_files_to_repo_as(
    state: &AppState,
    repo_name: &str,
    branch: &str,
    changes: &[FileChange],
    message: &str,
    account: Option<&str>,
) -> Result<(String, String)> {
    write_files_to_repo_at_tip(state, repo_name, branch, changes, message, account, None)
}

#[derive(Debug, thiserror::Error)]
#[error("playlist_revision_conflict")]
pub(crate) struct RefAdvanced;

/// Conditional writers preserve the exact parent against which they validated their request.
pub(crate) fn write_files_to_repo_at_tip(
    state: &AppState,
    repo_name: &str,
    branch: &str,
    changes: &[FileChange],
    message: &str,
    account: Option<&str>,
    expected_tip: Option<git2::Oid>,
) -> Result<(String, String)> {
    if changes.is_empty() {
        anyhow::bail!("no changes to commit");
    }
    let repo = git::open_repo_for_state(state, repo_name)
        .ok_or_else(|| anyhow::anyhow!("Repository not found"))?;
    enforce_publish_origin_fence(repo.path(), state.node_fqdn.as_deref())
        .map_err(|e| anyhow::anyhow!(e))?;
    let refname = format!("refs/heads/{}", branch);
    let sig = Signature::now("relay", "relay@local")?;
    let author = match account {
        Some(a) => Signature::now(a, &format!("{a}@irc.clevos"))?,
        None => sig.clone(),
    };
    let parent = repo
        .find_reference(&refname)
        .map_err(|_| anyhow::anyhow!("branch {branch} not found; push .relay.yaml via git first"))?
        .peel_to_commit()?;
    if expected_tip.is_some_and(|tip| tip != parent.id()) {
        return Err(RefAdvanced.into());
    }
    enforce_unsigned_http_allowed(
        &repo.path().to_path_buf(),
        branch,
        Some(&parent.id().to_string()),
    )
    .map_err(|e| anyhow::anyhow!(e))?;

    let mut edits: Vec<TreeEdit> = Vec::new();
    let mut files = std::collections::HashMap::new();
    for c in changes {
        let comps = safe_commit_path(&c.path)?;
        let blob = match &c.content {
            Some(bytes) => {
                files.insert(c.path.clone(), base64::encode(bytes));
                Some(repo.blob(bytes)?)
            }
            None => None,
        };
        edits.push((comps, blob));
    }
    let base_tree = parent.tree()?;
    let (tree_oid, _) = apply_tree_edits(&repo, Some(&base_tree), &edits)?;
    let new_tree = repo.find_tree(tree_oid)?;
    if new_tree.id() == base_tree.id() {
        anyhow::bail!("no changes: tree is identical to the current tip");
    }
    let commit_oid = repo.commit(None, &author, &sig, message, &new_tree, &[&parent])?;

    let ctx = git::HookContext {
        repo_path: repo.path().to_path_buf(),
        old_commit: parent.id().to_string(),
        new_commit: commit_oid.to_string(),
        refname: refname.clone(),
        branch: branch.to_string(),
        files,
        is_verified: true,
    };
    match git::execute_repo_hook(&ctx, "pre-commit") {
        Ok(false) => anyhow::bail!("pre-commit hook rejected the change"),
        Err(e) => anyhow::bail!("pre-commit hook error: {}", e),
        Ok(true) => {}
    }
    if let Some(tip) = expected_tip {
        repo.reference_matching(&refname, commit_oid, true, tip, message)
            .map_err(|error| match error.code() {
                git2::ErrorCode::Modified | git2::ErrorCode::NotFound => anyhow::Error::new(RefAdvanced),
                _ => error.into(),
            })?;
    } else {
        match repo.find_reference(&refname) {
            Ok(mut reference) => {
                reference.set_target(commit_oid, message)?;
            }
            Err(_) => {
                repo.reference(&refname, commit_oid, true, message)?;
            }
        }
    }
    let _ = git::execute_repo_hook(&ctx, "post-receive");
    git::ensure_indexed_with_retries(&ctx, 3).map_err(|e| {
        RepoEditError::Other(anyhow::anyhow!("SearchStore index failed after write: {e}"))
    })?;
    Ok((commit_oid.to_string(), branch.to_string()))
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
    let old_oid = parent_commit
        .as_ref()
        .map(|c| c.id().to_string())
        .unwrap_or_else(|| String::from("0000000000000000000000000000000000000000"));
    let commit_oid = if let Some(ref parent) = parent_commit {
        repo.commit(Some(&refname), &sig, &sig, &msg, &new_tree, &[parent])
            .map_err(|e| RepoEditError::Other(e.into()))?
    } else {
        repo.commit(Some(&refname), &sig, &sig, &msg, &new_tree, &[])
            .map_err(|e| RepoEditError::Other(e.into()))?
    };
    let ctx = git::HookContext {
        repo_path: repo.path().to_path_buf(),
        old_commit: old_oid,
        new_commit: commit_oid.to_string(),
        refname: refname.clone(),
        branch: branch.to_string(),
        files: Default::default(),
        is_verified: true,
    };
    let _ = git::execute_repo_hook(&ctx, "post-receive");
    git::ensure_indexed_with_retries(&ctx, 3).map_err(|e| {
        RepoEditError::Other(anyhow::anyhow!("SearchStore index failed after DELETE: {e}"))
    })?;
    Ok((commit_oid.to_string(), branch.to_string()))
}
