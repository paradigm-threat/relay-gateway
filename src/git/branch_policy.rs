//! Branch rules from `.relay.yaml`: resolve `*` / exact / default, verify SSH signatures per commit,
//! and enforce governance when `.relay.yaml` changes (parent allowlist must verify the commit).
//!
//! When [`RELAY_MASTER_CATALOG_PATH`] is set and `catalog/repos/` exists, catalog records can
//! supply signing keys (`signing_keys_source: catalog`) and branch feature overrides. See
//! `docs/RELAY_CATALOG.md`.

use std::io::Write;
use std::path::Path;
use std::process::Command;

use tempfile::NamedTempFile;

use crate::catalog_policy::{self, CatalogIndex, CatalogRepoRecord, RepoTier, SigningKeysSource};
use crate::git::read_git_config_from_revision;
use crate::types::{BranchRule, BranchRulesConfig};

#[cfg(not(test))]
static CATALOG_INDEX: std::sync::OnceLock<Option<CatalogIndex>> = std::sync::OnceLock::new();

#[cfg(not(test))]
fn catalog_index() -> Option<&'static CatalogIndex> {
    CATALOG_INDEX
        .get_or_init(|| {
            catalog_policy::catalog_path_from_env()
                .and_then(|p| catalog_policy::try_load_catalog_index(&p))
        })
        .as_ref()
}

fn repo_slug_from_path(repo_path: &Path) -> String {
    repo_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
        .trim_end_matches(".git")
        .to_string()
}

fn catalog_record_for_repo(repo_path: &Path) -> Option<CatalogRepoRecord> {
    let slug = repo_slug_from_path(repo_path);
    let lookup = |idx: &CatalogIndex| catalog_policy::catalog_record_for_slug(idx, &slug).cloned();
    // Tests reload from env so PUT/DELETE fixtures can set RELAY_MASTER_CATALOG_PATH.
    #[cfg(test)]
    {
        return catalog_policy::catalog_path_from_env()
            .and_then(|p| catalog_policy::try_load_catalog_index(&p))
            .and_then(|idx| lookup(&idx));
    }
    #[cfg(not(test))]
    {
        catalog_index().and_then(lookup)
    }
}

pub fn catalog_requires_signed_history(repo_path: &Path) -> bool {
    catalog_record_for_repo(repo_path).is_some_and(|record| record.require_signed_history)
}

/// Reject client `receive-pack` / HTTP PUT/DELETE when this node is not catalog `publish_origin`.
///
/// Empty or omitted `publish_origin` = no fence (compat). Do **not** call this from peer-fetch.
pub fn enforce_publish_origin_fence(
    repo_path: &Path,
    public_hostname: Option<&str>,
) -> Result<(), String> {
    let rec = catalog_record_for_repo(repo_path);
    enforce_publish_origin_fence_for_record(
        rec.as_ref(),
        public_hostname,
        &repo_slug_from_path(repo_path),
    )
}

/// Same as [`enforce_publish_origin_fence`] with an explicit catalog record (tests).
pub fn enforce_publish_origin_fence_for_record(
    record: Option<&CatalogRepoRecord>,
    public_hostname: Option<&str>,
    repo_slug: &str,
) -> Result<(), String> {
    let Some(rec) = record else {
        return Ok(());
    };
    let origin = match rec.publish_origin.as_deref().map(str::trim) {
        Some(s) if !s.is_empty() => s,
        _ => return Ok(()),
    };
    let want = catalog_policy::normalize_domain(origin);
    let have = public_hostname
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(catalog_policy::normalize_domain)
        .unwrap_or_default();
    if !have.is_empty() && have == want {
        return Ok(());
    }
    let this_host = if have.is_empty() {
        "(unset RELAY_PUBLIC_HOSTNAME)".to_string()
    } else {
        have
    };
    Err(format!(
        "this node ({this_host}) is not the catalog publish_origin for {repo_slug} \
(publish_origin={origin}). Push git://{origin}:9418/{repo_slug}.git — not fleet.relaygateway.net"
    ))
}

/// Catalog record for `repo_path` when this node is its **publish_origin** (any branch).
pub fn publish_origin_record(
    repo_path: &Path,
    public_hostname: Option<&str>,
) -> Option<CatalogRepoRecord> {
    let rec = catalog_record_for_repo(repo_path)?;
    let origin = rec.publish_origin.as_deref()?.trim();
    if origin.is_empty() {
        return None;
    }
    enforce_publish_origin_fence_for_record(
        Some(&rec),
        public_hostname,
        &repo_slug_from_path(repo_path),
    )
    .ok()?;
    Some(rec)
}

/// Catalog `publish_origin` FQDN configured for `repo_path` (whether or not this node is it).
pub fn catalog_publish_origin(repo_path: &Path) -> Option<String> {
    let rec = catalog_record_for_repo(repo_path)?;
    let o = rec.publish_origin.as_deref()?.trim().to_string();
    if o.is_empty() {
        None
    } else {
        Some(o)
    }
}

/// When this node is catalog **publish_origin** and `branch` is the catalog publish branch,
/// return the record so the update hook can gate mesh sync before receive-pack ACK.
pub fn publish_origin_push_gate(
    repo_path: &Path,
    branch: &str,
    public_hostname: Option<&str>,
) -> Option<CatalogRepoRecord> {
    let rec = catalog_record_for_repo(repo_path)?;
    let origin = rec.publish_origin.as_deref()?.trim();
    if origin.is_empty() {
        return None;
    }
    enforce_publish_origin_fence_for_record(
        Some(&rec),
        public_hostname,
        &repo_slug_from_path(repo_path),
    )
    .ok()?;
    if branch != rec.publish_branch {
        return None;
    }
    Some(rec)
}

const ZERO_OID: &str = "0000000000000000000000000000000000000000";

/// Resolve rule for `branch`: exact name in `branches`, then `name == "*"`, then `default`.
pub fn resolve_branch_rule(branch: &str, config: &BranchRulesConfig) -> Option<BranchRule> {
    if let Some(ref branches) = config.branches {
        for b in branches {
            if b.name == branch {
                return Some(b.rule.clone());
            }
        }
        for b in branches {
            if b.name == "*" {
                return Some(b.rule.clone());
            }
        }
    }
    config.default.clone()
}

/// True if commits on this branch must be cryptographically signed and key-allowlisted.
pub fn branch_requires_signature(rule: &BranchRule) -> bool {
    if rule.allow_unsigned == Some(true) {
        return false;
    }
    if rule.require_signed == Some(false) {
        return false;
    }
    true
}

/// `merge-base(refs/heads/main|master, tip)` when that ref exists; else `None` (use full `tip` history).
fn merge_base_with_default_branch(repo_path: &Path, tip: &str) -> Result<Option<String>, String> {
    for name in ["main", "master"] {
        let pref = format!("refs/heads/{}", name);
        let has = Command::new("git")
            .arg("-C")
            .arg(repo_path)
            .arg("show-ref")
            .arg("--verify")
            .arg(&pref)
            .output()
            .map_err(|e| format!("git show-ref: {}", e))?;
        if !has.status.success() {
            continue;
        }
        let out = Command::new("git")
            .arg("-C")
            .arg(repo_path)
            .arg("merge-base")
            .arg(&pref)
            .arg(tip)
            .output()
            .map_err(|e| format!("git merge-base: {}", e))?;
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout);
            let b = s.trim().to_string();
            if b.len() >= 40 {
                return Ok(Some(b));
            }
        }
    }
    Ok(None)
}

/// List commits in `old_oid..new_oid` (exclusive old, inclusive new), oldest first.
///
/// When `old_oid` is all zeros (**new ref**), use `merge-base(default_branch, new_oid)..new_oid` so we
/// do not walk pre-policy history (Policy I for branches created from `main`).
pub fn rev_list_range(
    repo_path: &Path,
    old_oid: &str,
    new_oid: &str,
) -> Result<Vec<String>, String> {
    if new_oid == ZERO_OID || new_oid.len() < 40 {
        return Ok(vec![]);
    }
    let range_arg = if old_oid == ZERO_OID || old_oid.chars().all(|c| c == '0') {
        match merge_base_with_default_branch(repo_path, new_oid)? {
            Some(base) if base != new_oid => format!("{}..{}", base, new_oid),
            Some(_) => return Ok(vec![]),
            None => new_oid.to_string(),
        }
    } else {
        format!("{}..{}", old_oid, new_oid)
    };
    rev_list(repo_path, &range_arg)
}

fn rev_list(repo_path: &Path, revision: &str) -> Result<Vec<String>, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_path)
        .arg("rev-list")
        .arg("--reverse")
        .arg(revision)
        .output()
        .map_err(|e| format!("git rev-list: {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "git rev-list failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let v: Vec<String> = s
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    Ok(v)
}

fn first_parent(repo_path: &Path, commit: &str) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_path)
        .arg("rev-parse")
        .arg(format!("{}^", commit))
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

fn relay_yaml_changed(repo_path: &Path, parent: &str, commit: &str) -> bool {
    let out = match Command::new("git")
        .arg("-C")
        .arg(repo_path)
        .arg("diff-tree")
        .arg("--no-commit-id")
        .arg("-q")
        .arg(parent)
        .arg(commit)
        .arg("--")
        .arg(".relay.yaml")
        .output()
    {
        Ok(o) => o,
        Err(_) => return false,
    };
    out.status.code() == Some(1)
}

fn allowed_signers_body_from_lines(key_lines: &[String]) -> Result<String, String> {
    if key_lines.is_empty() {
        return Err("branch rule requires signing but allowedKeys is empty".into());
    }
    let mut buf = String::new();
    for line in key_lines {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let is_ssh_key = |word: &str| {
            word.starts_with("ssh-") || word.starts_with("ecdsa-sha2-") || word.starts_with("sk-")
        };
        let first_is_key = t.split_whitespace().next().is_some_and(is_ssh_key);
        if first_is_key || !t.split_whitespace().any(is_ssh_key) {
            buf.push_str("* ");
        }
        buf.push_str(t);
        buf.push('\n');
    }
    if buf.is_empty() {
        return Err("allowedKeys had no usable SSH public key lines".into());
    }
    Ok(buf)
}

fn allowed_signers_body(rule: &BranchRule) -> Result<String, String> {
    let keys = match &rule.allowed_keys {
        Some(k) if !k.is_empty() => k.clone(),
        _ => {
            if rule
                .allowed_key_fingerprints
                .as_ref()
                .map(|v| !v.is_empty())
                .unwrap_or(false)
            {
                return Err(
                    "allowedKeyFingerprints requires matching allowedKeys (SSH pub lines) for verification"
                        .into(),
                );
            }
            return Err("branch rule requires signing but allowedKeys is empty".into());
        }
    };
    allowed_signers_body_from_lines(&keys)
}

fn commit_committer_iso8601(repo_path: &Path, commit: &str) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_path)
        .arg("log")
        .arg("-1")
        .arg("--format=%cI")
        .arg(commit)
        .output()
        .map_err(|e| format!("git log committer date: {}", e))?;
    if !out.status.success() {
        return Err(format!("git log committer date for {} failed", commit));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn merge_parent_count(repo_path: &Path, commit: &str) -> Result<usize, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_path)
        .arg("rev-list")
        .arg("--parents")
        .arg("-n")
        .arg("1")
        .arg(commit)
        .output()
        .map_err(|e| format!("git rev-list parents: {}", e))?;
    if !out.status.success() {
        return Err(format!("rev-list parents for {} failed", commit));
    }
    let line = String::from_utf8_lossy(&out.stdout);
    let parts: Vec<_> = line.split_whitespace().collect();
    if parts.is_empty() {
        return Ok(0);
    }
    Ok(parts.len().saturating_sub(1))
}

fn apply_catalog_branch_flags(
    rule: &BranchRule,
    catalog: Option<&CatalogRepoRecord>,
    branch: &str,
) -> BranchRule {
    let mut r = rule.clone();
    if let Some(rec) = catalog {
        let allows_unsigned = rec
            .branch_feature_allows_unsigned(branch)
            .or_else(|| rec.require_signed_history.then_some(false));
        if let Some(allows_unsigned) = allows_unsigned {
            r.allow_unsigned = Some(allows_unsigned);
            r.require_signed = Some(!allows_unsigned);
        }
    }
    r
}

fn effective_allowed_keys_for_verify(
    rule: &BranchRule,
    catalog: Option<&CatalogRepoRecord>,
) -> Result<Vec<String>, String> {
    let repo_keys = rule.allowed_keys.clone().unwrap_or_default();
    let Some(rec) = catalog else {
        return Ok(repo_keys);
    };
    if !rec.uses_catalog_signing() {
        return Ok(repo_keys);
    }
    let catalog_verify = rec.verify_key_lines();
    match rec.signing_keys_source {
        SigningKeysSource::Catalog => {
            if catalog_verify.is_empty() && repo_keys.is_empty() {
                return Err(
                    "catalog signing_keys_source=catalog but no signing_keys in catalog record"
                        .into(),
                );
            }
            Ok(if catalog_verify.is_empty() {
                repo_keys
            } else {
                catalog_verify
            })
        }
        SigningKeysSource::Hybrid => {
            if catalog_verify.is_empty() {
                return Ok(repo_keys);
            }
            let cat_set: std::collections::HashSet<_> =
                catalog_verify.iter().map(|s| s.trim()).collect();
            let inter: Vec<String> = repo_keys
                .into_iter()
                .filter(|k| cat_set.contains(k.trim()))
                .collect();
            if inter.is_empty() {
                return Err(
                    "hybrid signing: no overlap between repo allowedKeys and catalog signing_keys"
                        .into(),
                );
            }
            Ok(inter)
        }
        SigningKeysSource::Repo => Ok(repo_keys),
    }
}

fn reject_foreign_repo_keys(
    rule: &BranchRule,
    catalog: Option<&CatalogRepoRecord>,
) -> Result<(), String> {
    let Some(rec) = catalog else {
        return Ok(());
    };
    if rec.tier != RepoTier::Hosted || !rec.uses_catalog_signing() {
        return Ok(());
    }
    let repo_keys = match &rule.allowed_keys {
        Some(k) if !k.is_empty() => k,
        _ => return Ok(()),
    };
    let verify: std::collections::HashSet<_> = rec
        .verify_key_lines()
        .iter()
        .map(|s| s.trim().to_string())
        .collect();
    for k in repo_keys {
        if !verify.contains(k.trim()) {
            return Err(format!(
                "hosted catalog mode: repo allowedKeys contains key not in catalog signing_keys"
            ));
        }
    }
    Ok(())
}

fn authorize_catalog_signer(
    repo_path: &Path,
    commit: &str,
    rec: &CatalogRepoRecord,
) -> Result<(), String> {
    let active = rec.authorize_key_lines();
    if active.is_empty() {
        return Err("catalog record has no active signing keys".into());
    }
    let active_body = allowed_signers_body_from_lines(&active)?;
    if git_verify_commit_with_allowed_signers(repo_path, commit, &active_body).is_ok() {
        return Ok(());
    }
    let committer = commit_committer_iso8601(repo_path, commit)?;
    for entry in rec.normalized_signing_keys() {
        if entry.status != "disabled" {
            continue;
        }
        let line = entry.public_key.trim().to_string();
        if line.is_empty() {
            continue;
        }
        let body = allowed_signers_body_from_lines(&[line])?;
        if git_verify_commit_with_allowed_signers(repo_path, commit, &body).is_ok() {
            let disabled_at = entry.disabled_at.as_deref().unwrap_or("");
            if !disabled_at.is_empty() && committer.as_str() >= disabled_at {
                return Err(format!(
                    "commit {}: signer key disabled at {} (committer {})",
                    commit, disabled_at, committer
                ));
            }
            return Ok(());
        }
    }
    Err(format!(
        "commit {}: signature not from an active catalog signing key",
        commit
    ))
}

fn git_verify_commit_with_allowed_signers(
    repo_path: &Path,
    commit: &str,
    signers_body: &str,
) -> Result<(), String> {
    let mut tmp = NamedTempFile::new().map_err(|e| e.to_string())?;
    tmp.write_all(signers_body.as_bytes())
        .map_err(|e| e.to_string())?;
    tmp.flush().map_err(|e| e.to_string())?;
    let path = tmp.path().to_owned();
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_path)
        .arg("-c")
        .arg(format!("gpg.ssh.allowedSignersFile={}", path.display()))
        .arg("verify-commit")
        .arg(commit)
        .output()
        .map_err(|e| format!("git verify-commit: {}", e))?;
    drop(tmp);
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        Err(format!(
            "git verify-commit {} failed: {}{}",
            commit, stderr, stdout
        ))
    }
}

fn verify_commit_for_rule(
    repo_path: &Path,
    commit: &str,
    rule: &BranchRule,
    catalog: Option<&CatalogRepoRecord>,
) -> Result<(), String> {
    reject_foreign_repo_keys(rule, catalog)?;
    if !branch_requires_signature(rule) {
        return Ok(());
    }
    let strict = catalog.filter(|record| record.require_signed_history);
    let keys = match strict {
        Some(record) => record.authorize_key_lines(),
        None => effective_allowed_keys_for_verify(rule, catalog)?,
    };
    let body = allowed_signers_body_from_lines(&keys)?;
    git_verify_commit_with_allowed_signers(repo_path, commit, &body)?;
    if let Some(rec) = catalog {
        if strict.is_none() && rec.uses_catalog_signing() {
            authorize_catalog_signer(repo_path, commit, rec)?;
        }
    }
    Ok(())
}

pub fn enforce_push_range(
    repo_path: &Path,
    old_oid: &str,
    new_oid: &str,
    branch: &str,
) -> Result<(), String> {
    let rec = catalog_record_for_repo(repo_path);
    enforce_push_range_with_catalog(repo_path, old_oid, new_oid, branch, rec.as_ref())
}

pub fn enforce_push_range_with_catalog(
    repo_path: &Path,
    old_oid: &str,
    new_oid: &str,
    branch: &str,
    catalog: Option<&CatalogRepoRecord>,
) -> Result<(), String> {
    if new_oid == ZERO_OID {
        return Ok(());
    }
    if let Some(rec) = catalog.filter(|rec| rec.require_signed_history) {
        if rec.signing_keys_source != SigningKeysSource::Catalog || rec.authorize_key_lines().is_empty() {
            return Err("signed history requires active catalog signing keys".into());
        }
        let repo = git2::Repository::open(repo_path).map_err(|e| e.to_string())?;
        if repo.is_shallow() {
            return Err("signed history requires a complete repository".into());
        }
        let root = git2::Oid::from_str(&rec.relay_root_commit).map_err(|e| e.to_string())?;
        let candidate = git2::Oid::from_str(new_oid).map_err(|e| e.to_string())?;
        // Git's CLI sees receive-pack's quarantine and alternate object directories.
        let roots = Command::new("git").arg("-C").arg(repo_path)
            .args(["rev-list", "--max-parents=0", &candidate.to_string()])
            .output().map_err(|e| e.to_string())?;
        if !roots.status.success() || String::from_utf8_lossy(&roots.stdout).trim() != root.to_string() {
            return Err("incoming history must have the catalog signing root as its only root commit".into());
        }
    }
    let commits = if old_oid == ZERO_OID && catalog.is_some_and(|rec| rec.require_signed_history) {
        rev_list(repo_path, new_oid)?
    } else {
        rev_list_range(repo_path, old_oid, new_oid)?
    };
    for commit in commits {
        enforce_single_commit_with_catalog(repo_path, &commit, branch, catalog)?;
    }
    Ok(())
}

/// Check every exposed branch of a new signed repository before publishing any of its refs.
pub fn enforce_catalog_admission(
    repo_path: &Path,
    record: &CatalogRepoRecord,
) -> Result<(), String> {
    if !record.require_signed_history {
        return Err("catalog record does not require signed history".into());
    }
    let repo = git2::Repository::open_bare(repo_path).map_err(|e| e.to_string())?;
    repo.find_reference(&format!("refs/heads/{}", record.publish_branch))
        .map_err(|e| format!("candidate publish branch is missing: {e}"))?;
    if repo.references_glob("refs/tags/*").map_err(|e| e.to_string())?.next().is_some() {
        return Err("signed catalog repositories only publish branch refs".into());
    }
    for reference in repo.references_glob("refs/heads/*").map_err(|e| e.to_string())? {
        let reference = reference.map_err(|e| e.to_string())?;
        let branch = reference.name().and_then(|name| name.strip_prefix("refs/heads/"))
            .ok_or("candidate has an invalid branch ref")?;
        let tip = reference.target().ok_or("candidate branch has no tip")?;
        enforce_push_range_with_catalog(repo_path, ZERO_OID, &tip.to_string(), branch, Some(record))?;
    }
    Ok(())
}

/// Validate **every** commit reachable from `refs/heads/<branch>` (oldest first), using the same
/// rules as pre-receive per-commit checks. Use after history repair so no ancestor can fail
/// [`enforce_push_range`] when fleet evaluates a large `old..new` catch-up window.
///
/// When `first_parent_only` is true, uses `git rev-list --first-parent` (linearized main); when
/// false, follows merges into the branch like a full `rev-list`.
pub fn enforce_all_commits_on_branch(
    repo_path: &Path,
    branch: &str,
    first_parent_only: bool,
) -> Result<(), String> {
    let refname = format!("refs/heads/{}", branch);
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(repo_path)
        .arg("rev-list")
        .arg("--reverse");
    if first_parent_only {
        cmd.arg("--first-parent");
    }
    cmd.arg(&refname);
    let out = cmd.output().map_err(|e| format!("git rev-list: {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "git rev-list failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let commits: Vec<String> = s
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    for commit in commits {
        let rec = catalog_record_for_repo(repo_path);
        enforce_single_commit_with_catalog(repo_path, &commit, branch, rec.as_ref())?;
    }
    Ok(())
}

pub fn enforce_single_commit(repo_path: &Path, commit: &str, branch: &str) -> Result<(), String> {
    let rec = catalog_record_for_repo(repo_path);
    enforce_single_commit_with_catalog(repo_path, commit, branch, rec.as_ref())
}

fn enforce_single_commit_with_catalog(
    repo_path: &Path,
    commit: &str,
    branch: &str,
    catalog: Option<&CatalogRepoRecord>,
) -> Result<(), String> {
    let git_config = read_git_config_from_revision(repo_path, commit).ok_or_else(|| {
        format!(
            "commit {}: missing or invalid .relay.yaml (no commits allowed without policy)",
            commit
        )
    })?;

    let rules_config = git_config
        .branch_rules
        .ok_or_else(|| format!("commit {}: .relay.yaml has no git.branchRules", commit))?;

    let rule = resolve_branch_rule(branch, &rules_config).ok_or_else(|| {
        format!(
            "commit {}: branch {:?} is not covered by branchRules (no matching rule or *)",
            commit, branch
        )
    })?;
    let rule = apply_catalog_branch_flags(&rule, catalog, branch);

    verify_commit_for_rule(repo_path, commit, &rule, catalog)?;

    if let Some(rec) = catalog {
        if rec.merge_to_publish_requires_catalog_signer(branch) {
            if merge_parent_count(repo_path, commit)? >= 2 {
                if !rec.uses_catalog_signing() {
                    return Err(format!(
                        "commit {}: merge into publish branch requires catalog signing_keys",
                        commit
                    ));
                }
                authorize_catalog_signer(repo_path, commit, rec)?;
            }
        }
    }

    if let Some(rec) = catalog {
        crate::git::binary_policy::enforce_commit_no_disallowed_binaries(
            repo_path,
            commit,
            crate::git::binary_policy::allow_binary_files(Some(rec)),
        )?;
    }

    if let Some(parent) = first_parent(repo_path, commit) {
        if crate::git::privileged_policy::privileged_relay_yaml_changed(repo_path, &parent, commit)
        {
            let parent_git =
                read_git_config_from_revision(repo_path, &parent).ok_or_else(|| {
                    format!(
                        "commit {}: parent {} has no readable .relay.yaml for admin check",
                        commit, parent
                    )
                })?;
            let parent_rules = parent_git.branch_rules.ok_or_else(|| {
                format!(
                    "commit {}: parent has no branchRules for admin check",
                    commit
                )
            })?;
            let parent_rule = resolve_branch_rule(branch, &parent_rules).ok_or_else(|| {
                format!(
                    "commit {}: parent policy does not cover branch {:?}",
                    commit, branch
                )
            })?;
            let parent_rule = apply_catalog_branch_flags(&parent_rule, catalog, branch);
            let admin_rule = crate::git::privileged_policy::admin_rule_from_parent(&parent_rule)?;
            verify_commit_for_rule(repo_path, commit, &admin_rule, catalog)?;
        } else if relay_yaml_changed(repo_path, &parent, commit) {
            let parent_git =
                read_git_config_from_revision(repo_path, &parent).ok_or_else(|| {
                    format!(
                        "commit {}: parent {} has no readable .relay.yaml for governance check",
                        commit, parent
                    )
                })?;
            let parent_rules = parent_git.branch_rules.ok_or_else(|| {
                format!(
                    "commit {}: parent has no branchRules for governance",
                    commit
                )
            })?;
            let parent_rule = resolve_branch_rule(branch, &parent_rules).ok_or_else(|| {
                format!(
                    "commit {}: parent policy does not cover branch {:?}",
                    commit, branch
                )
            })?;
            let parent_rule = apply_catalog_branch_flags(&parent_rule, catalog, branch);
            if branch_requires_signature(&parent_rule) {
                verify_commit_for_rule(repo_path, commit, &parent_rule, catalog)?;
            }
        }
    }

    Ok(())
}

pub fn enforce_unsigned_http_allowed(
    repo_path: &Path,
    branch: &str,
    parent_oid: Option<&str>,
) -> Result<(), String> {
    let rev = parent_oid.ok_or_else(|| {
        "cannot evaluate branch policy on empty branch without a parent commit".to_string()
    })?;

    let git_config = read_git_config_from_revision(repo_path, rev).ok_or_else(|| {
        "missing or invalid .relay.yaml on branch tip (HTTP write rejected)".to_string()
    })?;

    let rules_config = git_config
        .branch_rules
        .ok_or_else(|| ".relay.yaml has no git.branchRules (HTTP write rejected)".to_string())?;

    let rule = resolve_branch_rule(branch, &rules_config).ok_or_else(|| {
        format!(
            "branch {:?} is not covered by branchRules (HTTP write rejected)",
            branch
        )
    })?;

    let catalog = catalog_record_for_repo(repo_path);
    let rule = apply_catalog_branch_flags(&rule, catalog.as_ref(), branch);
    if branch_requires_signature(&rule) {
        return Err(
            "HTTP write would create an unsigned commit on a branch that requires signed commits"
                .into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::BranchRuleNamed;

    fn rule(req: Option<bool>, uns: Option<bool>) -> BranchRule {
        BranchRule {
            require_signed: req,
            allowed_keys: None,
            admin_keys: None,
            allowed_key_fingerprints: None,
            allow_unsigned: uns,
        }
    }

    #[test]
    fn signed_catalog_history_overrides_repo_unsigned_rule() {
        let local = rule(Some(false), Some(true));
        let mut record = rec_with_origin(None);
        assert!(!branch_requires_signature(&apply_catalog_branch_flags(&local, Some(&record), "main")));
        record.require_signed_history = true;
        assert!(branch_requires_signature(&apply_catalog_branch_flags(&local, Some(&record), "main")));
    }

    #[test]
    fn catalog_admission_verifies_a_signed_root_and_every_branch() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("fixture.git");
        let key = dir.path().join("test-key");
        let run = |program: &str, args: &[&str]| {
            let output = Command::new(program).args(args).output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        run("ssh-keygen", &["-q", "-t", "ed25519", "-N", "", "-C", "fixture@example.test", "-f", key.to_str().unwrap()]);
        run("git", &["init", "--bare", repo.to_str().unwrap()]);
        let repo = git2::Repository::open_bare(repo).unwrap();
        let policy = repo.blob(b"git:\n  branchRules:\n    default: { requireSigned: false, allowUnsigned: true }\n").unwrap();
        let mut builder = repo.treebuilder(None).unwrap();
        builder.insert(".relay.yaml", policy, 0o100644).unwrap();
        let tree_oid = builder.write().unwrap();
        let git_dir = repo.path().to_str().unwrap();
        let tree_id = tree_oid.to_string();
        let root = run("git", &[
            "-C", git_dir, "-c", "user.name=Relay Fixture", "-c", "user.email=relay@example.test",
            "-c", "gpg.format=ssh", "-c", &format!("user.signingkey={}", key.display()),
            "commit-tree", "-S", &tree_id, "-m", "signed root",
        ]);
        let root_oid = git2::Oid::from_str(&root).unwrap();
        repo.reference("refs/heads/main", root_oid, false, "test").unwrap();
        let mut record = rec_with_origin(None);
        record.require_signed_history = true;
        record.relay_root_commit = root;
        record.allowed_keys = vec![std::fs::read_to_string(key.with_extension("pub")).unwrap().trim().into()];
        enforce_catalog_admission(repo.path(), &record).unwrap();

        let signature = git2::Signature::now("Relay Fixture", "relay@example.test").unwrap();
        let root_commit = repo.find_commit(root_oid).unwrap();
        let tree = repo.find_tree(tree_oid).unwrap();
        let unsigned = repo.commit(None, &signature, &signature, "unsigned child", &tree, &[&root_commit]).unwrap();
        repo.reference("refs/heads/unsigned", unsigned, false, "test").unwrap();
        assert!(enforce_catalog_admission(repo.path(), &record).unwrap_err().contains("verify-commit"));
    }

    #[test]
    fn resolve_exact_over_wildcard() {
        let cfg = BranchRulesConfig {
            default: None,
            branches: Some(vec![
                BranchRuleNamed {
                    name: "*".into(),
                    rule: rule(Some(true), Some(false)),
                },
                BranchRuleNamed {
                    name: "develop".into(),
                    rule: rule(Some(false), Some(true)),
                },
            ]),
        };
        assert!(branch_requires_signature(
            &resolve_branch_rule("main", &cfg).unwrap()
        ));
        assert!(!branch_requires_signature(
            &resolve_branch_rule("develop", &cfg).unwrap()
        ));
    }

    #[test]
    fn uncovered_branch_is_none() {
        let cfg = BranchRulesConfig {
            default: None,
            branches: Some(vec![BranchRuleNamed {
                name: "main".into(),
                rule: rule(Some(true), None),
            }]),
        };
        assert!(resolve_branch_rule("feature", &cfg).is_none());
    }

    fn rec_with_origin(origin: Option<&str>) -> CatalogRepoRecord {
        CatalogRepoRecord {
            schema: None,
            repo: "demo-repo".into(),
            tier: crate::catalog_policy::RepoTier::Hosted,
            forge_url: None,
            relay_root_commit: "a".repeat(40),
            approved_head: None,
            publish_branch: "main".into(),
            publish_origin: origin.map(|s| s.to_string()),
            owner_key_id: None,
            signing_keys: vec![],
            allowed_keys: vec![],
            signing_keys_source: crate::catalog_policy::SigningKeysSource::Catalog,
            require_signed_history: false,
            domains: vec![],
            branch_features: None,
            limits: None,
            last_history_reset: None,
            description: None,
            ssr_cache: None,
            client_hook: None,
            default_client_hook: None,
            access: None,
        }
    }

    #[test]
    fn publish_origin_match_allows() {
        let rec = rec_with_origin(Some("iad1.relaygateway.net"));
        assert!(enforce_publish_origin_fence_for_record(
            Some(&rec),
            Some("iad1.relaygateway.net"),
            "demo-repo",
        )
        .is_ok());
        assert!(enforce_publish_origin_fence_for_record(
            Some(&rec),
            Some("IAD1.relaygateway.net."),
            "demo-repo",
        )
        .is_ok());
    }

    #[test]
    fn publish_origin_mismatch_rejects_and_names_fqdn() {
        let rec = rec_with_origin(Some("iad1.relaygateway.net"));
        let err = enforce_publish_origin_fence_for_record(
            Some(&rec),
            Some("lon1.relaygateway.net"),
            "demo-repo",
        )
        .expect_err("mismatch must reject");
        assert!(err.contains("iad1.relaygateway.net"), "{err}");
        assert!(
            err.contains("git://iad1.relaygateway.net:9418/demo-repo.git"),
            "{err}"
        );
        assert!(err.contains("lon1.relaygateway.net"), "{err}");
        assert!(err.contains("fleet.relaygateway.net"), "{err}");
    }

    #[test]
    fn publish_origin_omitted_allows() {
        let rec = rec_with_origin(None);
        assert!(enforce_publish_origin_fence_for_record(
            Some(&rec),
            Some("lon1.relaygateway.net"),
            "demo-repo",
        )
        .is_ok());
        let rec_empty = rec_with_origin(Some("  "));
        assert!(enforce_publish_origin_fence_for_record(
            Some(&rec_empty),
            Some("lon1.relaygateway.net"),
            "demo-repo",
        )
        .is_ok());
        assert!(enforce_publish_origin_fence_for_record(
            None,
            Some("lon1.relaygateway.net"),
            "demo-repo",
        )
        .is_ok());
    }

    #[test]
    fn publish_origin_unset_hostname_rejects_when_origin_set() {
        let rec = rec_with_origin(Some("iad1.relaygateway.net"));
        let err = enforce_publish_origin_fence_for_record(Some(&rec), None, "demo-repo")
            .expect_err("no hostname must fail closed");
        assert!(err.contains("unset RELAY_PUBLIC_HOSTNAME"), "{err}");
        assert!(err.contains("iad1.relaygateway.net"), "{err}");
        let err = enforce_publish_origin_fence_for_record(Some(&rec), Some("  "), "files")
            .expect_err("blank hostname must fail closed");
        assert!(err.contains("unset RELAY_PUBLIC_HOSTNAME"), "{err}");
        assert!(err.contains("files"), "{err}");
    }

    #[test]
    fn publish_origin_strips_port_and_case() {
        let rec = rec_with_origin(Some("iad1.relaygateway.net:9418"));
        assert!(enforce_publish_origin_fence_for_record(
            Some(&rec),
            Some("IAD1.relaygateway.net"),
            "demo-repo",
        )
        .is_ok());
        assert!(enforce_publish_origin_fence_for_record(
            Some(&rec),
            Some("iad1.relaygateway.net:443"),
            "demo-repo",
        )
        .is_ok());
    }

    #[test]
    fn missing_catalog_record_does_not_fence() {
        let p = std::path::Path::new("/opt/relay/data/zz-no-such-repo-fence-test.git");
        assert!(enforce_publish_origin_fence(p, Some("lon1.relaygateway.net")).is_ok());
        assert!(enforce_publish_origin_fence(p, None).is_ok());
    }
}
