use base64::engine::general_purpose::STANDARD as B64_ENGINE;
use base64::Engine;
use relay_server::git::{execute_repo_hook, publish_origin_push_gate, HookContext};
use relay_server::post_push_sync::{
    format_mesh_sync_failure, git_revert_ref, git_update_ref, wait_peers_match_tip, MeshSyncStatus,
    ZERO_OID,
};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use tracing::{debug, error, info, warn, Level};
use tracing_subscriber::FmtSubscriber;

fn main() -> anyhow::Result<()> {
    // Force write to stderr so we see it in git daemon logs
    eprintln!("[relay-hook-handler] Hook started");

    let subscriber = FmtSubscriber::builder()
        .with_max_level(Level::INFO)
        .finish();
    tracing::subscriber::set_global_default(subscriber).ok();
    relay_server::notify::install_panic_hook();

    let args: Vec<String> = std::env::args().collect();
    let hook_path = args.get(0).map(PathBuf::from).unwrap_or_default();
    let hook_name = hook_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown");

    let git_dir = std::env::var("GIT_DIR")
        .map(PathBuf::from)
        .or_else(|_| std::env::current_dir())?;

    let absolute_git_dir = if git_dir.is_absolute() {
        git_dir.clone()
    } else {
        std::env::current_dir()?.join(&git_dir)
    };

    if hook_name == "update" {
        handle_update_hook(&absolute_git_dir, &args);
        return Ok(());
    }

    // Git hooks like pre-receive and post-receive get input from stdin
    // Format: <old-value> SP <new-value> SP <ref-name> LF
    let mut input = String::new();
    io::stdin().read_to_string(&mut input)?;

    let hostname = public_hostname();

    for line in input.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }

        let old_commit = parts[0].to_string();
        let new_commit = parts[1].to_string();
        let refname = parts[2].to_string();
        let branch = refname
            .strip_prefix("refs/heads/")
            .unwrap_or(&refname)
            .to_string();

        let mut ctx = HookContext {
            repo_path: absolute_git_dir.clone(),
            old_commit: old_commit.clone(),
            new_commit: new_commit.clone(),
            refname: refname.clone(),
            branch: branch.clone(),
            is_verified: false,
            files: std::collections::HashMap::new(),
        };

        // Extract changed files using git CLI (quarantine-aware)
        if let Ok(fs) = extract_changed_files(&ctx.repo_path, &old_commit, &new_commit) {
            ctx.files = fs;
        }

        // Publish-origin fence, then branch rules, before execute_repo_hook.
        if hook_name == "pre-receive" {
            if let Err(e) =
                relay_server::git::enforce_publish_origin_fence(&ctx.repo_path, hostname.as_deref())
            {
                error!("publish_origin fence: {}", e);
                eprintln!("[relay-hook-handler] publish_origin fence: {}", e);
                let repo_slug = relay_server::notify::normalize_repo_slug(
                    ctx.repo_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("unknown.git"),
                );
                relay_server::notify::notify_pre_receive_rejection(
                    &repo_slug,
                    &ctx.branch,
                    &ctx.refname,
                    &ctx.old_commit,
                    &ctx.new_commit,
                    &e,
                );
                std::process::exit(1);
            }
            match enforce_branch_rules(&ctx) {
                Ok(_) => ctx.is_verified = true,
                Err(e) => {
                    error!("Branch rule violation: {}", e);
                    eprintln!("[relay-hook-handler] Branch rule violation: {}", e);
                    let repo_slug = relay_server::notify::normalize_repo_slug(
                        ctx.repo_path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("unknown.git"),
                    );
                    relay_server::notify::notify_pre_receive_rejection(
                        &repo_slug,
                        &ctx.branch,
                        &ctx.refname,
                        &ctx.old_commit,
                        &ctx.new_commit,
                        &e.to_string(),
                    );
                    std::process::exit(1);
                }
            }
            // Park SSR QA: reject tips that fail CleverScript SSR / HTML quality.
            if let Err(e) = relay_server::git::ssr_pre_receive::enforce_ssr_pre_receive_qa(
                &ctx.repo_path,
                &ctx.branch,
                &ctx.old_commit,
                &ctx.new_commit,
            ) {
                error!("SSR pre-receive QA: {}", e);
                eprintln!("[relay-hook-handler] SSR pre-receive QA:\n{}", e);
                let repo_slug = relay_server::notify::normalize_repo_slug(
                    ctx.repo_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("unknown.git"),
                );
                relay_server::notify::notify_pre_receive_rejection(
                    &repo_slug,
                    &ctx.branch,
                    &ctx.refname,
                    &ctx.old_commit,
                    &ctx.new_commit,
                    &e,
                );
                std::process::exit(1);
            }
            // Fail-closed SearchStore warm for catalog publish_branch before tip ACK.
            if is_catalog_publish_branch(&ctx) && !new_commit.chars().all(|c| c == '0') {
                if let Err(e) =
                    relay_server::git::ensure_indexed_with_retries(&ctx, 3)
                {
                    error!("SearchStore index (publish_branch) failed: {}", e);
                    eprintln!(
                        "[relay-hook-handler] SearchStore index failed for publish_branch {}:\n{}",
                        ctx.branch, e
                    );
                    let repo_slug = relay_server::notify::normalize_repo_slug(
                        ctx.repo_path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("unknown.git"),
                    );
                    relay_server::notify::notify_pre_receive_rejection(
                        &repo_slug,
                        &ctx.branch,
                        &ctx.refname,
                        &ctx.old_commit,
                        &ctx.new_commit,
                        &format!("SearchStore index failed: {e}"),
                    );
                    std::process::exit(1);
                }
            }
        }

        if !execute_repo_hook(&ctx, hook_name)? {
            error!("Hook {} failed for {}", hook_name, ctx.refname);
            relay_server::notify::notify_hook_error(
                hook_name,
                &format!("configured hook failed for {}", ctx.refname),
            );
            std::process::exit(1);
        }

        // post-receive: index inline (QUERY is read-only). Slack / autoPush stay async.
        if hook_name == "post-receive" {
            let repo_slug = relay_server::notify::normalize_repo_slug(
                ctx.repo_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("unknown.git"),
            );
            let sid = std::env::var("RELAY_SERVER_ID").ok();
            let node = public_hostname();
            relay_server::notify::spawn_commit_update_notify_blocking(
                "git_push",
                &repo_slug,
                &ctx.branch,
                &ctx.new_commit,
                sid.as_deref(),
                node.as_deref(),
            );
            // Index inline so QUERY never JITs (idempotent if pre-receive already warmed).
            if let Err(e) = relay_server::git::ensure_indexed_with_retries(&ctx, 3) {
                error!(error = %e, "post-receive index failed after retries");
                eprintln!("[relay-hook-handler] post-receive index failed: {e}");
            }
            // Thin IPFS: pin tip CIDs into local Kubo without blocking the git ACK.
            {
                let bare = ctx.repo_path.clone();
                let branch = ctx.branch.clone();
                relay_server::git::ipfs::spawn_pin_repo_tip(bare, branch);
            }
            // Park SSR cache: enqueue CleverScript bake after tip passed pre-receive QA.
            relay_server::git::ssr_pre_receive::spawn_enqueue_ssr_bake(
                ctx.repo_path.clone(),
                ctx.branch.clone(),
                ctx.new_commit.clone(),
            );
            // autoPush can hang on a dead peer — run with per-origin timeout in a thread.
            {
                let ctx_ap = ctx.clone();
                std::thread::spawn(move || {
                    if let Err(e) = handle_auto_push(&ctx_ap) {
                        error!("Auto-push failed: {}", e);
                    }
                });
            }

            let repo_slug = relay_server::notify::normalize_repo_slug(
                ctx.repo_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("unknown.git"),
            );
            if relay_server::git::catalog_apply::is_relay_master_slug(&repo_slug) {
                // Catalog apply stays sync (reclone wiring); still prefer not to grow this.
                relay_server::git::catalog_apply::handle_relay_master_post_receive(&ctx);
            } else if publish_origin_push_gate(&ctx.repo_path, &ctx.branch, hostname.as_deref())
                .is_none()
            {
                // Publish-origin mesh sync runs in the update hook; other nodes notify here.
                let cfg = git2::Repository::open_bare(&ctx.repo_path)
                    .ok()
                    .and_then(|repo| {
                        relay_server::git::read_relay_config(&repo, &ctx.new_commit)
                    })
                    .unwrap_or_default();
                eprintln!(
                    "[relay-hook-handler] post-receive tip-notify {} {} {}",
                    repo_slug, ctx.branch, ctx.new_commit
                );
                relay_server::peer_notify::notify_after_push(
                    &repo_slug,
                    &ctx.branch,
                    &ctx.new_commit,
                    &cfg,
                );
            }
        }
    }

    Ok(())
}

/// IRC mesh gate: ask the local gateway to publish `SYNC` on `#relay` and wait for every replica `ACK`.
fn wait_via_irc_mesh(
    repo_slug: &str,
    branch: &str,
    new_commit: &str,
    old_commit: &str,
) -> relay_server::post_push_sync::MeshSyncWaitResult {
    use relay_server::post_push_sync::{MeshSyncStatus, MeshSyncWaitResult, PeerTipRow};
    let wait_secs = relay_server::post_push_sync::mesh_sync_wait_secs();
    let prev = (old_commit != ZERO_OID).then_some(old_commit);
    match relay_server::irc_mesh::announce_blocking(repo_slug, branch, new_commit, prev, wait_secs) {
        Ok(resp) => relay_server::irc_mesh::to_wait_result(&resp),
        Err(e) => MeshSyncWaitResult {
            status: MeshSyncStatus::Fail,
            peers: vec![PeerTipRow {
                host: "gateway(#relay)".into(),
                sha: None,
                match_publisher: false,
                error: Some(format!("{e:?}")),
            }],
            timed_out: false,
        },
    }
}

fn public_hostname() -> Option<String> {
    std::env::var("RELAY_PUBLIC_HOSTNAME")
        .or_else(|_| std::env::var("RELAY_NODE_FQDN"))
        .ok()
}

/// Catalog publish-origin push: publish tip early, notify peers, wait for mesh match.
/// Hard-fail (exit 1) on timeout so receive-pack returns `ng` to the client.
fn handle_update_hook(git_dir: &Path, args: &[String]) {
    if args.len() < 4 {
        return;
    }
    let refname = args[1].as_str();
    let old_commit = args[2].as_str();
    let new_commit = args[3].as_str();

    if !refname.starts_with("refs/heads/") {
        return;
    }
    // Branch delete — no mesh gate.
    if new_commit == ZERO_OID {
        return;
    }

    let branch = refname
        .strip_prefix("refs/heads/")
        .unwrap_or(refname)
        .to_string();
    let hostname = public_hostname();

    let Some(_rec) = publish_origin_push_gate(git_dir, &branch, hostname.as_deref()) else {
        return;
    };

    let repo_slug = relay_server::notify::normalize_repo_slug(
        git_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown.git"),
    );

    eprintln!(
        "[relay-hook-handler] update mesh-sync {} {} {}",
        repo_slug, branch, new_commit
    );

    if let Err(e) = git_update_ref(git_dir, refname, new_commit, old_commit) {
        eprintln!("remote: mesh sync: failed to publish tip: {e}");
        std::process::exit(1);
    }

    let cfg = git2::Repository::open_bare(git_dir)
        .ok()
        .and_then(|repo| relay_server::git::read_relay_config(&repo, new_commit))
        .unwrap_or_default();
    let wait = if relay_server::irc_mesh::mesh_mode_active() {
        wait_via_irc_mesh(&repo_slug, &branch, new_commit, old_commit)
    } else {
        relay_server::peer_notify::notify_after_push(&repo_slug, &branch, new_commit, &cfg);
        wait_peers_match_tip(&repo_slug, &branch, new_commit)
    };
    if wait.status == MeshSyncStatus::Success {
        eprintln!(
            "[relay-hook-handler] mesh sync ok {} {} ({} peers)",
            repo_slug,
            &new_commit[..7.min(new_commit.len())],
            wait.peers.len()
        );
        // Publish-origin update advances the tip here so receive-pack's final
        // update fails and post-receive never runs. Enqueue SSR bake now —
        // must be synchronous: this process exits as soon as we return, which
        // would kill a spawned thread before the job file is written.
        if let Err(e) = relay_server::git::ssr_pre_receive::enqueue_ssr_bake_job(
            git_dir,
            &branch,
            new_commit,
        ) {
            eprintln!("[relay-hook-handler] SSR bake enqueue failed: {e}");
        }
        return;
    }

    if let Err(e) = git_revert_ref(git_dir, refname, old_commit, new_commit) {
        eprintln!("remote: mesh sync: revert failed: {e}");
    }
    let msg = format_mesh_sync_failure(&wait);
    eprintln!("remote: mesh sync failed: {msg}");
    std::process::exit(1);
}

fn enforce_branch_rules(ctx: &HookContext) -> anyhow::Result<()> {
    if !ctx.refname.starts_with("refs/heads/") {
        if ctx.new_commit != ZERO_OID && relay_server::git::catalog_requires_signed_history(&ctx.repo_path) {
            anyhow::bail!("signed catalog repositories only publish branch refs");
        }
        return Ok(());
    }
    relay_server::git::enforce_push_range(
        &ctx.repo_path,
        &ctx.old_commit,
        &ctx.new_commit,
        &ctx.branch,
    )
    .map_err(|e| anyhow::anyhow!("{}", e))
}

fn autopush_timeout_secs() -> u64 {
    std::env::var("RELAY_AUTOPUSH_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(60)
}

fn handle_auto_push(ctx: &HookContext) -> anyhow::Result<()> {
    // Avoid infinite loops if we are already in a sync operation
    if std::env::var("RELAY_SYNC_IN_PROGRESS").is_ok() {
        debug!(
            "Sync already in progress, skipping auto-push for {}",
            ctx.branch
        );
        return Ok(());
    }

    let repo = git2::Repository::open_bare(&ctx.repo_path)?;
    let config = match relay_server::git::read_relay_config(&repo, &ctx.new_commit) {
        Some(c) => c,
        None => return Ok(()),
    };

    let git_config = match config.git {
        Some(c) => c,
        None => return Ok(()),
    };

    let auto_push = match git_config.auto_push {
        Some(ap) => ap,
        None => return Ok(()),
    };

    if !auto_push.branches.contains(&ctx.branch) && !auto_push.branches.contains(&"*".to_string()) {
        return Ok(());
    }

    info!(
        "Starting auto-push for branch {} to {} peers",
        ctx.branch,
        auto_push.origin_list.len()
    );

    let repo_name = ctx
        .repo_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown.git");

    let timeout_secs = autopush_timeout_secs();
    let mut any_failed = false;
    for origin in auto_push.origin_list {
        let push_url = if origin.contains("://") || origin.contains("@") {
            origin.clone()
        } else {
            format!("git://{}/{}", origin, repo_name)
        };

        info!(
            "Pushing {} to {} (timeout {}s)",
            ctx.branch, push_url, timeout_secs
        );
        eprintln!(
            "[relay-hook-handler] Pushing {} to {} (timeout {}s)",
            ctx.branch, push_url, timeout_secs
        );

        // Bound wait: `timeout(1)` from coreutils on fleet Linux.
        let mut cmd = std::process::Command::new("timeout");
        cmd.arg(format!("{}s", timeout_secs))
            .arg("git")
            .arg("-C")
            .arg(&ctx.repo_path)
            .arg("push")
            .arg(&push_url)
            .arg(format!("{}:{}", ctx.branch, ctx.branch))
            .env("RELAY_SYNC_IN_PROGRESS", "1");

        match cmd.output() {
            Ok(output) => {
                // GNU timeout: 124 = timed out
                if output.status.code() == Some(124) {
                    any_failed = true;
                    let detail = format!("auto-push timed out after {}s", timeout_secs);
                    error!("Failed to push to {}: {}", origin, detail);
                    relay_server::notify::notify_auto_push_error(&origin, &detail);
                } else if !output.status.success() {
                    any_failed = true;
                    let detail = String::from_utf8_lossy(&output.stderr).to_string();
                    error!("Failed to push to {}: {}", origin, detail);
                    relay_server::notify::notify_auto_push_error(&origin, &detail);
                } else {
                    info!("Successfully pushed to {}", origin);
                }
            }
            Err(e) => {
                any_failed = true;
                error!("Error executing git push to {}: {}", origin, e);
                relay_server::notify::notify_auto_push_error(&origin, &e.to_string());
            }
        }
    }

    if any_failed {
        anyhow::bail!("one or more auto-push targets failed (see logs / Slack per origin)");
    }
    Ok(())
}

/// True when this bare's catalog record lists `ctx.branch` as `publish_branch`.
fn is_catalog_publish_branch(ctx: &HookContext) -> bool {
    let slug = ctx
        .repo_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim_end_matches(".git");
    if slug.is_empty() {
        return false;
    }
    let Some(path) = relay_server::catalog_policy::catalog_path_from_env() else {
        return false;
    };
    let Some(index) = relay_server::catalog_policy::try_load_catalog_index(&path) else {
        return false;
    };
    relay_server::catalog_policy::catalog_record_for_slug(&index, slug)
        .map(|r| r.publish_branch == ctx.branch)
        .unwrap_or(false)
}

fn extract_changed_files(
    repo_path: &std::path::Path,
    old_rev: &str,
    new_rev: &str,
) -> anyhow::Result<std::collections::HashMap<String, String>> {
    let mut files = std::collections::HashMap::new();

    // Get list of changed files
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo_path)
        .arg("diff-tree")
        .arg("-r")
        .arg("--no-commit-id")
        .arg("--name-only")
        .arg(old_rev)
        .arg(new_rev)
        .output()?;

    if !output.status.success() {
        return Ok(files);
    }

    let paths = String::from_utf8_lossy(&output.stdout);
    for path in paths.lines().filter(|l| !l.is_empty()) {
        // Extract content for each path
        let content_out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo_path)
            .arg("show")
            .arg(format!("{}:{}", new_rev, path))
            .output()?;

        if content_out.status.success() {
            files.insert(path.to_string(), B64_ENGINE.encode(&content_out.stdout));
        }
    }

    Ok(files)
}
