//! Phase 16 C3/C3b/C4 — file-history curation against allowlisted git roots.
//!
//! Default roots from `path_allow`: `~/.clevos/shell` + `~/Desktop` (`$CLEVOS_DESKTOP`).
//! Shell root honors `RELAY_SI_CURATION_REPO` / `CLEVOS_SHELL_OVERLAY`. Missing or
//! non-git roots are skipped (no surprise commits on a messy Desktop). Does **not**
//! require `RELAY_OS_MCP_REAL_EXEC` (that flag gates shutdown/apt/etc.).
//! C4: refuse raw binaries (match tip pre-commit / IPFS pointer policy).
//! Home-wide / Documents curation remains out of scope.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::si_console_state::CurationRules;

/// Extensions refused in curated git history (keep in sync with `templates/repo-rules/pre-commit`).
const BINARY_EXT: &[&str] = &[
    "mp4", "mkv", "mov", "avi", "webm", "mp3", "wav", "flac", "zip", "tar", "gz", "7z", "iso",
    "png", "jpg", "jpeg", "gif", "webp", "ico", "pdf", "wasm", "so", "dylib", "dll", "exe", "o",
    "a",
];

static SCHEDULER_STARTED: AtomicBool = AtomicBool::new(false);

/// Resolve the primary curation git root (shell overlay — used by `os_git_*`).
pub fn resolve_curation_repo() -> PathBuf {
    if let Ok(p) = std::env::var("RELAY_SI_CURATION_REPO") {
        let t = p.trim();
        if !t.is_empty() {
            return expand_home(t);
        }
    }
    if let Ok(p) = std::env::var("CLEVOS_SHELL_OVERLAY") {
        let t = p.trim();
        if !t.is_empty() {
            return expand_home(t);
        }
    }
    expand_home("~/.clevos/shell")
}

/// Strip trailing glob suffixes (`/**`, `/*`, `*`).
fn strip_glob_suffix(glob: &str) -> &str {
    let mut s = glob.trim();
    loop {
        if let Some(n) = s.strip_suffix("/**") {
            s = n;
            continue;
        }
        if let Some(n) = s.strip_suffix("/*") {
            s = n;
            continue;
        }
        if s.ends_with('*') && !s.ends_with("**") {
            if let Some(n) = s.strip_suffix('*') {
                s = n.trim_end_matches('/');
                continue;
            }
        }
        break;
    }
    s
}

fn is_shell_overlay_path(stripped: &str) -> bool {
    matches!(
        stripped,
        "~/.clevos/shell" | "$CLEVOS_SHELL_OVERLAY" | "$RELAY_SI_CURATION_REPO"
    ) || stripped.ends_with("/.clevos/shell")
}

fn is_desktop_path(stripped: &str) -> bool {
    matches!(stripped, "~/Desktop" | "$CLEVOS_DESKTOP" | "$HOME/Desktop")
        || stripped.ends_with("/Desktop")
}

/// Map one `path_allow` glob to a concrete directory (env overrides applied).
pub fn glob_to_curation_root(glob: &str) -> PathBuf {
    let stripped = strip_glob_suffix(glob);
    if is_shell_overlay_path(stripped) {
        return resolve_curation_repo();
    }
    if is_desktop_path(stripped) {
        if let Ok(d) = std::env::var("CLEVOS_DESKTOP") {
            let t = d.trim();
            if !t.is_empty() {
                return expand_home(t);
            }
        }
        return expand_home("~/Desktop");
    }
    expand_home(stripped)
}

/// All curation roots from rules `path_allow` (deduped). Missing/non-git skipped at cycle time.
pub fn resolve_curation_repos(rules: &CurationRules) -> Vec<PathBuf> {
    let allows = if rules.path_allow.is_empty() {
        CurationRules::default().path_allow
    } else {
        rules.path_allow.clone()
    };
    let mut out: Vec<PathBuf> = Vec::new();
    for glob in &allows {
        let root = glob_to_curation_root(glob);
        if !out.iter().any(|p| p == &root) {
            out.push(root);
        }
    }
    out
}

fn expand_home(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    if p == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(p)
}

fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("failed to spawn git: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if out.status.success() {
        Ok(stdout)
    } else {
        Err(format!(
            "git {} failed ({}): {}",
            args.first().unwrap_or(&""),
            out.status.code().unwrap_or(-1),
            if stderr.is_empty() { stdout } else { stderr }
        ))
    }
}

fn is_git_repo(path: &Path) -> bool {
    path.join(".git").exists()
        || git(path, &["rev-parse", "--is-inside-work-tree"])
            .map(|s| s == "true")
            .unwrap_or(false)
}

/// C4 — raw binary path (`.ipfs.json` pointers allowed).
pub fn is_binary_curation_path(rel: &str) -> bool {
    let norm = rel.replace('\\', "/");
    let base = norm.rsplit('/').next().unwrap_or(norm.as_str());
    if base.ends_with(".ipfs.json") {
        return false;
    }
    if let Some((_, ext)) = base.rsplit_once('.') {
        let e = ext.to_ascii_lowercase();
        if BINARY_EXT.iter().any(|x| *x == e) {
            return true;
        }
    }
    false
}

/// Quiet-hours window like `22-6` or `22:00-06:00` (local wall clock).
pub fn in_quiet_hours(spec: Option<&str>, hour_local: u8) -> bool {
    let Some(raw) = spec.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let parts: Vec<&str> = raw.split('-').collect();
    if parts.len() != 2 {
        return false;
    }
    let parse_h = |s: &str| -> Option<u8> {
        let s = s.trim();
        if let Some((h, _)) = s.split_once(':') {
            h.parse().ok()
        } else {
            s.parse().ok()
        }
    };
    let (Some(start), Some(end)) = (parse_h(parts[0]), parse_h(parts[1])) else {
        return false;
    };
    if start == end {
        return false;
    }
    if start < end {
        hour_local >= start && hour_local < end
    } else {
        // wraps midnight
        hour_local >= start || hour_local < end
    }
}

pub fn local_hour_now_public() -> u8 {
    local_hour_now()
}

fn local_hour_now() -> u8 {
    // Local offset via libc is heavy; use UTC hour adjusted by TZ env when present,
    // else UTC. Product docs say "local hour" — read TZ offset minutes if set.
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let utc_hour = ((secs / 3600) % 24) as i32;
    let offset_h = std::env::var("TZ_OFFSET_HOURS")
        .ok()
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or_else(|| {
            // Best-effort: parse `date +%z` once
            Command::new("date")
                .arg("+%z")
                .output()
                .ok()
                .and_then(|o| {
                    let s = String::from_utf8_lossy(&o.stdout);
                    let s = s.trim();
                    if s.len() >= 3 {
                        s[0..3].parse::<i32>().ok()
                    } else {
                        None
                    }
                })
                .unwrap_or(0)
        });
        ((((utc_hour + offset_h) % 24) + 24) % 24) as u8
}

fn scheduler_enabled() -> bool {
    match std::env::var("RELAY_SI_CURATION_SCHEDULER")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "0" | "false" | "no" | "off" | "disabled" => false,
        "1" | "true" | "yes" | "on" => true,
        // Default on when unset — C3b product default for appliance/local gateway.
        "" => true,
        _ => true,
    }
}

/// Background daily / idle curation loop (non-blocking; spawned once).
pub fn spawn_scheduler() -> bool {
    if !scheduler_enabled() {
        return false;
    }
    if SCHEDULER_STARTED.swap(true, Ordering::SeqCst) {
        return true;
    }
    thread::Builder::new()
        .name("si-curation-scheduler".into())
        .spawn(|| {
            // Stagger first tick so HTTP can bind.
            thread::sleep(Duration::from_secs(15));
            loop {
                let _ = scheduler_tick();
                thread::sleep(Duration::from_secs(60));
            }
        })
        .is_ok()
}

fn day_bucket(secs: u64) -> u64 {
    secs / 86_400
}

/// One scheduler evaluation: daily catch-up and/or idle debounce.
pub fn scheduler_tick() -> Value {
    let mut st = crate::si_console_state::store();
    let rules = st.curation_get_rules();
    let enabled = rules
        .pointer("/rules/enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    if !enabled {
        return json!({ "ok": true, "skipped": true, "reason": "disabled" });
    }
    let cadence = rules
        .pointer("/rules/cadence")
        .and_then(|v| v.as_str())
        .unwrap_or("daily")
        .to_string();
    if cadence == "manual" {
        return json!({ "ok": true, "skipped": true, "reason": "manual" });
    }
    let quiet = rules
        .pointer("/rules/quiet_hours")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let hour = local_hour_now();
    if in_quiet_hours(quiet.as_deref(), hour) {
        return json!({ "ok": true, "skipped": true, "reason": "quiet_hours", "hour": hour });
    }
    let daily_hour = rules
        .pointer("/rules/daily_hour_local")
        .and_then(|v| v.as_u64())
        .unwrap_or(2) as u8;
    let idle_secs = rules
        .pointer("/rules/idle_debounce_sec")
        .and_then(|v| v.as_u64())
        .unwrap_or(120);
    let last = rules
        .get("last_run_at")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let want_daily = matches!(cadence.as_str(), "daily" | "daily_plus_idle")
        && hour == daily_hour
        && day_bucket(last) < day_bucket(now);
    let want_idle = matches!(cadence.as_str(), "idle" | "daily_plus_idle") && {
        let path_allow: Vec<String> = rules
            .pointer("/rules/path_allow")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_else(|| CurationRules::default().path_allow);
        let mut tmp = CurationRules::default();
        tmp.path_allow = path_allow;
        let due = now.saturating_sub(last) >= idle_secs;
        due && resolve_curation_repos(&tmp).into_iter().any(|repo| {
            repo.is_dir()
                && is_git_repo(&repo)
                && porcelain_entries(&repo)
                    .map(|e| !e.is_empty())
                    .unwrap_or(false)
        })
    };

    if !want_daily && !want_idle {
        return json!({
            "ok": true,
            "skipped": true,
            "reason": "not_due",
            "hour": hour,
            "cadence": cadence,
        });
    }

    let msg = if want_daily {
        format!("curation: scheduled daily batch (hour {hour})")
    } else {
        format!("curation: scheduled idle batch ({idle_secs}s)")
    };
    // Confirm=true: scheduler is the trusted auto path for allowlisted overlay.
    let result = st.curation_run_once(Some(&msg), true);
    json!({
        "ok": true,
        "triggered": true,
        "want_daily": want_daily,
        "want_idle": want_idle,
        "result": result,
    })
}

/// Simple deny-glob check (suffix / segment oriented — enough for seed deny list).
pub fn path_denied(rel: &str, deny: &[String]) -> bool {
    let norm = rel.replace('\\', "/");
    for d in deny {
        let pat = d.trim().trim_start_matches("**/").trim_end_matches("/**");
        let pat = pat.trim_start_matches('*').trim_end_matches('*');
        if pat.is_empty() {
            continue;
        }
        if norm.contains(pat.trim_matches('/')) || norm.ends_with(pat.trim_start_matches('*')) {
            return true;
        }
        // `**/.env*` style
        if pat.contains(".env") && norm.rsplit('/').next().unwrap_or("").starts_with(".env") {
            return true;
        }
        if pat.ends_with(".key") && norm.ends_with(".key") {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone)]
pub struct DirtyEntry {
    pub path: String,
    pub status: String,
}

/// Parse `git status --porcelain` into relative paths (untracked + modified + staged).
pub fn porcelain_entries(cwd: &Path) -> Result<Vec<DirtyEntry>, String> {
    let out = git(cwd, &["status", "--porcelain", "-uall"])?;
    let mut entries = Vec::new();
    for line in out.lines() {
        if line.len() < 3 {
            continue;
        }
        // Porcelain: two status columns, then whitespace, then path (or "old -> new").
        let status = line.get(..2).unwrap_or("").to_string();
        let rest = line.get(2..).unwrap_or("").trim();
        let path = if let Some((_, newp)) = rest.split_once(" -> ") {
            newp.trim().trim_matches('"').to_string()
        } else {
            rest.trim_matches('"').to_string()
        };
        if path.is_empty() {
            continue;
        }
        entries.push(DirtyEntry { path, status });
    }
    Ok(entries)
}

fn current_branch(cwd: &Path) -> String {
    git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_else(|_| "HEAD".into())
}

fn head_sha_short(cwd: &Path) -> Option<String> {
    git(cwd, &["rev-parse", "--short", "HEAD"]).ok()
}

/// Run one curation cycle against every existing git root in `path_allow`.
pub fn run_curation_cycle(rules: &CurationRules, message: &str) -> Value {
    let roots = resolve_curation_repos(rules);
    let mut repos = Vec::new();
    let mut any_committed = false;
    let mut any_failed = false;
    let mut any_executed = false;
    let mut all_present_skipped = true;
    let mut present = 0u32;
    let mut binary_skips: Vec<Value> = Vec::new();

    for root in &roots {
        if !root.is_dir() || !is_git_repo(root) {
            repos.push(json!({
                "path": root.display().to_string(),
                "skipped": true,
                "reason": "missing_or_not_git",
                "committed": false,
                "ok": true,
            }));
            continue;
        }
        present += 1;
        let cycle = run_curation_cycle_at(root, rules, message);
        let ok = cycle.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
        let executed = cycle
            .get("executed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let committed = cycle
            .get("committed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let skipped = cycle
            .get("skipped")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !ok {
            any_failed = true;
        }
        if executed {
            any_executed = true;
        }
        if committed {
            any_committed = true;
            all_present_skipped = false;
        } else if !skipped {
            all_present_skipped = false;
        }
        if let Some(bins) = cycle.get("skipped_binaries").and_then(|v| v.as_array()) {
            binary_skips.extend(bins.iter().cloned());
        }
        repos.push(cycle);
    }

    let ok = !any_failed;
    let skipped = present == 0 || (all_present_skipped && !any_committed);
    // Backward-compatible top-level fields: prefer first committed repo, else first present.
    let primary = repos
        .iter()
        .find(|r| r.get("committed").and_then(|v| v.as_bool()).unwrap_or(false))
        .or_else(|| {
            repos
                .iter()
                .find(|r| r.get("repo").is_some() || r.get("path").is_some())
        });

    let mut out = json!({
        "ok": ok,
        "executed": any_executed || present > 0,
        "mode": "host",
        "committed": any_committed,
        "skipped": skipped,
        "repos": repos,
        "path_allow": rules.path_allow,
        "skipped_binaries": binary_skips,
        "ipfs_policy": "pointer_only",
        "message": message,
        "cadence": rules.cadence,
    });
    if let Some(p) = primary {
        if let Some(obj) = out.as_object_mut() {
            for key in [
                "repo",
                "branch",
                "sha",
                "paths",
                "denied",
                "reason",
                "error",
                "git_output",
            ] {
                if let Some(v) = p.get(key) {
                    obj.insert(key.to_string(), v.clone());
                }
            }
            if let Some(path) = p.get("path") {
                obj.entry("repo".to_string()).or_insert(path.clone());
            }
        }
    }
    if present == 0 {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("reason".into(), json!("no_git_roots"));
            obj.insert(
                "message".into(),
                json!(
                    "No allowlisted curation git roots found. Ensure shell overlay and/or Desktop are init'd (ensure-shell-overlay.sh / init-git-desktop.sh)."
                ),
            );
        }
    }
    out
}

/// Same as [`run_curation_cycle`] with an explicit repo root (tests + callers).
pub fn run_curation_cycle_at(repo: &Path, rules: &CurationRules, message: &str) -> Value {
    let repo = repo.to_path_buf();
    if !repo.is_dir() {
        return json!({
            "ok": false,
            "executed": false,
            "mode": "host",
            "repo": repo.display().to_string(),
            "error": "curation_repo_missing",
            "message": format!(
                "Curation root not found at {}. Run ensure-shell-overlay.sh or init-git-desktop.sh.",
                repo.display()
            ),
        });
    }
    if !is_git_repo(&repo) {
        return json!({
            "ok": false,
            "executed": false,
            "mode": "host",
            "repo": repo.display().to_string(),
            "error": "not_a_git_repo",
            "message": format!(
                "{} is not a git repo. Run ensure-shell-overlay.sh or init-git-desktop.sh.",
                repo.display()
            ),
        });
    }

    let all = match porcelain_entries(&repo) {
        Ok(e) => e,
        Err(e) => {
            return json!({
                "ok": false,
                "executed": false,
                "mode": "host",
                "repo": repo.display().to_string(),
                "error": "git_status_failed",
                "message": e,
            })
        }
    };

    let mut denied = Vec::new();
    let mut binaries = Vec::new();
    let mut staged_candidates = Vec::new();
    for e in &all {
        if path_denied(&e.path, &rules.path_deny) {
            denied.push(e.path.clone());
            continue;
        }
        if is_binary_curation_path(&e.path) {
            binaries.push(e.path.clone());
            continue;
        }
        staged_candidates.push(e.path.clone());
    }
    staged_candidates.sort();
    staged_candidates.dedup();

    let branch = current_branch(&repo);
    if staged_candidates.is_empty() {
        return json!({
            "ok": true,
            "executed": true,
            "mode": "host",
            "skipped": true,
            "reason": if all.is_empty() {
                "clean"
            } else if !binaries.is_empty() && denied.is_empty() {
                "binaries_only"
            } else {
                "all_denied"
            },
            "repo": repo.display().to_string(),
            "branch": branch,
            "dirty": all.iter().map(|e| &e.path).collect::<Vec<_>>(),
            "denied": denied,
            "skipped_binaries": binaries,
            "committed": false,
            "message": message,
            "cadence": rules.cadence,
            "ipfs_policy": "pointer_only",
        });
    }

    // Stage worktree then unstage denied + binary paths (C4 — tip pre-commit).
    if let Err(e) = git(&repo, &["add", "-A"]) {
        return json!({
            "ok": false,
            "executed": false,
            "mode": "host",
            "repo": repo.display().to_string(),
            "error": "git_add_failed",
            "message": e,
            "paths": staged_candidates,
        });
    }
    for p in denied.iter().chain(binaries.iter()) {
        let _ = git(&repo, &["reset", "-q", "HEAD", "--", p]);
    }

    let commit_msg = if rules.reasoned_messages {
        message.to_string()
    } else {
        "curation: checkpoint".into()
    };

    match git(
        &repo,
        &[
            "commit",
            "-m",
            &commit_msg,
            "--no-gpg-sign",
            "--no-verify", // hooks already copied for local tip; SI deny list is authoritative here
        ],
    ) {
        Ok(out) => {
            let sha = head_sha_short(&repo);
            json!({
                "ok": true,
                "executed": true,
                "mode": "host",
                "skipped": false,
                "committed": true,
                "repo": repo.display().to_string(),
                "branch": branch,
                "sha": sha,
                "paths": staged_candidates,
                "denied": denied,
                "skipped_binaries": binaries,
                "message": commit_msg,
                "cadence": rules.cadence,
                "ipfs_policy": "pointer_only",
                "git_output": out,
            })
        }
        Err(e) => {
            // Nothing to commit after add (race) or hook failure
            if e.contains("nothing to commit") {
                json!({
                    "ok": true,
                    "executed": true,
                    "mode": "host",
                    "skipped": true,
                    "reason": "nothing_to_commit",
                    "repo": repo.display().to_string(),
                    "branch": branch,
                    "paths": staged_candidates,
                    "denied": denied,
                    "committed": false,
                    "message": commit_msg,
                })
            } else {
                json!({
                    "ok": false,
                    "executed": false,
                    "mode": "host",
                    "repo": repo.display().to_string(),
                    "error": "git_commit_failed",
                    "message": e,
                    "paths": staged_candidates,
                })
            }
        }
    }
}

/// Real `git status` for the curation repo (or an explicit path under it).
pub fn git_status_host(path_arg: Option<&str>) -> Value {
    let repo = resolve_curation_repo();
    let cwd = path_arg
        .map(expand_home)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| repo.clone());
    if !cwd.is_dir() || !is_git_repo(&cwd) {
        return json!({
            "stub": false,
            "mode": "host",
            "ok": false,
            "path": cwd.display().to_string(),
            "error": "not_a_git_repo",
            "message": "path is missing or not a git work tree",
        });
    }
    match porcelain_entries(&cwd) {
        Ok(entries) => {
            let dirty: Vec<String> = entries.iter().map(|e| e.path.clone()).collect();
            json!({
                "stub": false,
                "mode": "host",
                "ok": true,
                "path": cwd.display().to_string(),
                "branch": current_branch(&cwd),
                "dirty": dirty,
                "staged": entries
                    .iter()
                    .filter(|e| e.status.chars().next().map(|c| c != ' ' && c != '?').unwrap_or(false))
                    .map(|e| e.path.clone())
                    .collect::<Vec<_>>(),
                "clean": entries.is_empty(),
                "message": "git status (host)",
            })
        }
        Err(e) => json!({
            "stub": false,
            "mode": "host",
            "ok": false,
            "path": cwd.display().to_string(),
            "error": e,
        }),
    }
}

pub fn git_log_host(path_arg: Option<&str>, limit: u64) -> Value {
    let repo = resolve_curation_repo();
    let cwd = path_arg
        .map(expand_home)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| repo.clone());
    if !cwd.is_dir() || !is_git_repo(&cwd) {
        return json!({
            "stub": false,
            "mode": "host",
            "ok": false,
            "path": cwd.display().to_string(),
            "error": "not_a_git_repo",
        });
    }
    let lim = limit.clamp(1, 50).to_string();
    match git(
        &cwd,
        &[
            "log",
            &format!("-{lim}"),
            "--pretty=format:%h%x09%s%x09%cr",
        ],
    ) {
        Ok(out) => {
            let commits: Vec<Value> = out
                .lines()
                .filter(|l| !l.is_empty())
                .map(|l| {
                    let mut parts = l.splitn(3, '\t');
                    json!({
                        "sha": parts.next().unwrap_or(""),
                        "subject": parts.next().unwrap_or(""),
                        "relative": parts.next().unwrap_or(""),
                    })
                })
                .collect();
            json!({
                "stub": false,
                "mode": "host",
                "ok": true,
                "path": cwd.display().to_string(),
                "limit": limit.clamp(1, 50),
                "commits": commits,
            })
        }
        Err(e) => json!({
            "stub": false,
            "mode": "host",
            "ok": false,
            "path": cwd.display().to_string(),
            "error": e,
        }),
    }
}

/// When true, os_git_* read/write the shell-overlay repo for real.
pub fn curation_real_git_enabled() -> bool {
    matches!(
        std::env::var("RELAY_SI_CURATION_REAL_GIT")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    ) || // C3 default: real git for the scoped overlay without enabling apt/shutdown
        std::env::var("RELAY_SI_CURATION_REAL_GIT").is_err()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static N: AtomicU64 = AtomicU64::new(0);

    fn tmp_repo() -> PathBuf {
        let n = N.fetch_add(1, Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("si-curation-repo-{n}"));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        git(&p, &["init", "-b", "main"]).unwrap();
        git(&p, &["config", "user.email", "si@clevos.test"]).unwrap();
        git(&p, &["config", "user.name", "SI Curation"]).unwrap();
        p
    }

    #[test]
    fn deny_matches_env_and_target() {
        let deny = vec![
            "**/.env*".into(),
            "**/target/**".into(),
            "**/*.key".into(),
        ];
        assert!(path_denied(".env", &deny));
        assert!(path_denied("chrome/.env.local", &deny));
        assert!(path_denied("native/target/debug/foo", &deny));
        assert!(path_denied("secrets/id.key", &deny));
        assert!(!path_denied("chrome/theme.yaml", &deny));
    }

    #[test]
    fn binary_paths_match_precommit_policy() {
        assert!(is_binary_curation_path("assets/shot.png"));
        assert!(is_binary_curation_path("clip.mp4"));
        assert!(!is_binary_curation_path("assets/shot.png.ipfs.json"));
        assert!(!is_binary_curation_path("chrome/theme.yaml"));
    }

    #[test]
    fn quiet_hours_wrap_midnight() {
        assert!(in_quiet_hours(Some("22-6"), 23));
        assert!(in_quiet_hours(Some("22-6"), 3));
        assert!(!in_quiet_hours(Some("22-6"), 12));
        assert!(in_quiet_hours(Some("9-17"), 10));
        assert!(!in_quiet_hours(None, 2));
    }

    #[test]
    fn run_cycle_skips_binaries_only() {
        let repo = tmp_repo();
        fs::write(repo.join("photo.png"), b"\x89PNG\r\nfake").unwrap();
        let rules = CurationRules::default();
        let res = run_curation_cycle_at(&repo, &rules, "curation: bin");
        assert_eq!(res["ok"], true, "cycle={res}");
        assert_eq!(res["skipped"], true);
        assert_eq!(res["reason"], "binaries_only");
        assert_eq!(res["ipfs_policy"], "pointer_only");
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn run_cycle_commits_dirty_overlay() {
        let repo = tmp_repo();
        fs::write(repo.join("note.txt"), "hello curation\n").unwrap();
        let rules = CurationRules::default();
        let res = run_curation_cycle_at(&repo, &rules, "curation: test batch");
        assert_eq!(res["ok"], true, "cycle={res}");
        assert_eq!(res["committed"], true, "cycle={res}");
        assert_eq!(res["mode"], "host");
        let status = porcelain_entries(&repo).unwrap();
        assert!(status.is_empty(), "tree should be clean after commit");
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn run_cycle_skips_when_clean() {
        let repo = tmp_repo();
        fs::write(repo.join("seed.txt"), "x\n").unwrap();
        let rules = CurationRules::default();
        let _ = run_curation_cycle_at(&repo, &rules, "curation: seed");
        let res = run_curation_cycle_at(&repo, &rules, "curation: again");
        assert_eq!(res["ok"], true, "cycle={res}");
        assert_eq!(res["skipped"], true);
        assert_eq!(res["reason"], "clean");
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn dual_root_commits_shell_and_desktop_skips_missing() {
        let shell = tmp_repo();
        let desk = tmp_repo();
        let missing = std::env::temp_dir().join(format!(
            "si-curation-missing-{}",
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&missing);
        fs::write(shell.join("a.txt"), "shell\n").unwrap();
        fs::write(desk.join("b.txt"), "desk\n").unwrap();

        std::env::set_var("RELAY_SI_CURATION_REPO", &shell);
        std::env::set_var("CLEVOS_DESKTOP", &desk);

        let mut rules = CurationRules::default();
        rules.path_allow = vec![
            "~/.clevos/shell/**".into(),
            "~/Desktop/**".into(),
            missing.display().to_string() + "/**",
        ];
        let res = run_curation_cycle(&rules, "curation: dual");
        assert_eq!(res["ok"], true, "cycle={res}");
        assert_eq!(res["committed"], true, "cycle={res}");
        let repos = res["repos"].as_array().expect("repos array");
        assert!(repos.len() >= 2, "repos={repos:?}");
        let committed: Vec<_> = repos
            .iter()
            .filter(|r| r.get("committed").and_then(|v| v.as_bool()) == Some(true))
            .collect();
        assert_eq!(committed.len(), 2, "repos={repos:?}");
        let skipped_missing = repos.iter().any(|r| {
            r.get("reason").and_then(|v| v.as_str()) == Some("missing_or_not_git")
        });
        assert!(skipped_missing, "expected missing root skip: {repos:?}");

        std::env::remove_var("RELAY_SI_CURATION_REPO");
        std::env::remove_var("CLEVOS_DESKTOP");
        let _ = fs::remove_dir_all(&shell);
        let _ = fs::remove_dir_all(&desk);
    }
}
