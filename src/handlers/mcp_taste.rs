//! MCP write/read tools for the taste tip and permanent-id `add_track` for the music tips.
//!
//! Writes are authenticated with `Authorization: Bearer $RELAY_MCP_WRITE_TOKEN` (writes are off
//! when the variable is unset), attributed to `X-Relay-User` (default `house` until accounts
//! exist), serialized by a process-wide lock, and limited to one taste commit per user per
//! interval (default one hour, `RELAY_TASTE_MIN_COMMIT_INTERVAL_SECS`). One tool call is one
//! commit, so a client sends its whole batch at once.

use crate::git::repo::read_file_from_repo;
use crate::handlers::write::{write_files_to_repo_as, write_files_to_repo_at_tip, FileChange, RefAdvanced};
use crate::taste::{
    self, build_filter_context, iso_utc, list_feedback, list_playlists, normalize_op, now_secs, plan_update,
    read_profile, run_filter_rules, CommitLimiter, FilterOptions, TasteStore, TASTE_WRITE_LOCK,
};
use crate::types::AppState;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

/// Who is calling an MCP tool (resolved from HTTP headers in `post_mcp`).
#[derive(Debug, Clone)]
pub struct McpCaller {
    pub user: String,
    pub authorized: bool,
    /// Bearer token as presented (per-repo `user_batch` tools check it against their own env var).
    pub bearer: String,
    /// Authenticated account, from a verified `Relay-Sig` device request. Replaces the self-asserted
    /// `X-Relay-User`: when set, `user` is this account.
    pub account: Option<String>,
    /// keyId of the device that signed the request.
    pub key_id: Option<String>,
    /// Why a presented `Relay-Sig` was refused (surfaced in the write-denied message).
    pub auth_error: Option<String>,
    pub gateway_grant: Option<GatewayGrant>,
}

/// Narrow access returned by the colocated passkey authority.
#[derive(Debug, Clone, Deserialize)]
pub struct GatewayGrant {
    active: bool,
    account: String,
    repo: String,
    branch: String,
    #[serde(default)]
    tool: String,
    #[serde(default)]
    tools: Vec<String>,
    scope: String,
}

impl GatewayGrant {
    pub fn allows(&self, repo: &str, branch: &str, tool: &str, handler: &str, op: &str) -> bool {
        if !self.active || self.repo != repo || self.branch != branch {
            return false;
        }
        if self.scope == "music.song-config.write" {
            return repo == super::mcp_song_config::REPO && branch == super::mcp_song_config::BRANCH
                && handler == "music_song_config" && op == tool
                && self.tools.iter().any(|allowed| allowed == tool)
                && matches!(tool, super::mcp_song_config::READ | super::mcp_song_config::UPDATE);
        }
        if self.scope == "music.import.write" {
            return repo == super::mcp_music_import::REPO && branch == super::mcp_music_import::BRANCH
                && handler == "music_import" && op == tool && super::mcp_music_import::TOOLS.contains(&tool)
                && self.tools.iter().any(|allowed| allowed == tool);
        }
        if self.scope == "music.playlists.write" {
            return repo == "clevos-music-taste" && branch == "main" && op == tool
                && self.tools.iter().any(|allowed| allowed == tool)
                && matches!((handler, op), ("taste_read", "list_taste") | ("taste_write", "save_playlist"));
        }
        self.tool == tool && matches!(
                (self.scope.as_str(), handler, op),
                ("si.staging.smoke.write", "user_batch", "record_assistant_smoke")
                        if repo == "clevos-si-staging" && branch == "assistant-smoke"
            ) || self.tool == tool && matches!(
                (self.scope.as_str(), handler, op),
                ("music.ratings.write", "taste_write", "batch_feedback")
                    | ("music.index.write", "music_add_track", "add_track")
            )
    }
}

impl McpCaller {
    pub fn anonymous() -> Self {
        Self {
            user: taste::DEFAULT_USER.to_string(),
            authorized: false,
            bearer: String::new(),
            account: None,
            key_id: None,
            auth_error: None,
            gateway_grant: None,
        }
    }

    /// Resolve the caller of a request: a verified `Relay-Sig` (device paired to an account) wins; otherwise the
    /// legacy shared-token path of [`Self::from_headers`] applies. `body` is the raw request body the device signed.
    pub fn from_request(headers: &axum::http::HeaderMap, method: &str, path: &str, body: &[u8]) -> Self {
        let mut caller = Self::from_headers(headers);
        let auth = headers.get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok());
        if !auth.map(|a| a.trim_start().starts_with(crate::device_auth::SCHEME)).unwrap_or(false) {
            return caller;
        }
        let now = crate::clevos_auth::now_secs() as i64;
        let verdict = crate::device_auth::DeviceStore::global()
            .lock()
            .map(|mut s| s.authenticate(auth, method, path, body, now))
            .unwrap_or(Err(crate::device_auth::AuthFail::Malformed));
        match verdict {
            Ok(id) => {
                caller.user = id.account.clone();
                caller.account = Some(id.account);
                caller.key_id = Some(id.key_id);
                caller.authorized = false;
            }
            Err(e) => caller.auth_error = Some(e.to_string()),
        }
        caller
    }

    pub async fn attach_gateway_grant(&mut self, repo: &str) {
        if self.account.is_some() || !self.bearer.starts_with("ctmcp_") {
            return;
        }
        let token = std::mem::take(&mut self.bearer);
        self.authorized = false;
        let Ok(key) = std::env::var("RELAY_GATEWAY_GRANT_KEY") else { return };
        if key.is_empty() {
            return;
        }
        static CLIENT: std::sync::OnceLock<Option<reqwest::Client>> = std::sync::OnceLock::new();
        let Some(client) = CLIENT.get_or_init(|| {
            reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(std::time::Duration::from_secs(3))
                .build()
                .ok()
        }) else { return };
        let issuer = if std::env::var("RELAY_MUSIC_STAGING").as_deref() == Ok("1") {
            "http://127.0.0.1:8795/mcp/internal/gateway-grant"
        } else {
            "http://127.0.0.1:8790/mcp/internal/gateway-grant"
        };
        let Ok(response) = client.post(issuer)
            .header("X-Relay-Grant-Key", key)
            .json(&json!({"token": token, "repo": repo}))
            .send().await else { return };
        if !response.status().is_success() {
            return;
        }
        let Ok(grant) = response.json::<GatewayGrant>().await else { return };
        self.apply_gateway_grant(repo, grant);
    }

    fn apply_gateway_grant(&mut self, repo: &str, grant: GatewayGrant) {
        if grant.active && grant.repo == repo && taste::valid_key(&grant.account, 40) {
            self.user = grant.account.clone();
            self.account = Some(grant.account.clone());
            self.authorized = false;
            self.bearer.clear();
            self.gateway_grant = Some(grant);
        }
    }

    fn denied(&self) -> ToolFailure {
        match &self.auth_error {
            Some(e) => other(format!("write access denied: {e}")),
            None => other("write access denied: pair this device and send Authorization: Relay-Sig (or the legacy write token)"),
        }
    }

    fn legacy_token_ok(&self) -> bool {
        self.authorized && !std::env::var("RELAY_MCP_WRITE_TOKEN").unwrap_or_default().is_empty()
    }

    /// Own-data writes (taste, user batches): any paired account, acting as itself; or the legacy token.
    pub fn require_account(&self) -> Result<(), ToolFailure> {
        if self.account.is_some() || self.legacy_token_ok() {
            Ok(())
        } else {
            Err(self.denied())
        }
    }

    /// Repo writes: the account needs at least `need` in the repo's `access` block (fleet.manage is owner
    /// everywhere). The legacy token still passes until it is retired.
    pub fn require_role(&self, repo: &str, need: crate::access::RepoRole) -> Result<(), ToolFailure> {
        match &self.account {
            Some(acct) => {
                let have = crate::access::repo_role(repo, Some(acct));
                if have >= need {
                    Ok(())
                } else {
                    Err(other(format!("write access denied: account {acct} is {have:?} in {repo}, needs {need:?}")))
                }
            }
            None if self.legacy_token_ok() => Ok(()),
            None => Err(self.denied()),
        }
    }

    /// `Authorization: Bearer <RELAY_MCP_WRITE_TOKEN>` and optional `X-Relay-User`.
    pub fn from_headers(headers: &axum::http::HeaderMap) -> Self {
        let token = std::env::var("RELAY_MCP_WRITE_TOKEN").unwrap_or_default();
        let presented = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or("");
        let authorized = !token.is_empty() && constant_time_eq(token.as_bytes(), presented.as_bytes());
        let user = headers
            .get("x-relay-user")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| taste::DEFAULT_USER.to_string());
        Self {
            user,
            authorized,
            bearer: presented.to_string(),
            account: None,
            key_id: None,
            auth_error: None,
            gateway_grant: None,
        }
    }
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[derive(Debug)]
pub enum ToolFailure {
    /// Taste commit limit hit; the caller may retry after this many seconds.
    RateLimited { retry_after_secs: u64 },
    Other(anyhow::Error),
}

impl From<anyhow::Error> for ToolFailure {
    fn from(e: anyhow::Error) -> Self {
        ToolFailure::Other(e)
    }
}

type ToolResult = Result<Value, ToolFailure>;

fn other(msg: impl Into<String>) -> ToolFailure {
    ToolFailure::Other(anyhow::anyhow!(msg.into()))
}

/// Git-tip backed [`TasteStore`].
pub struct GitStore {
    pub repo_full: PathBuf,
    pub branch: String,
}

impl TasteStore for GitStore {
    fn read(&self, path: &str) -> Option<String> {
        read_file_from_repo(&self.repo_full, &self.branch, path)
            .ok()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    fn list(&self, dir: &str) -> Vec<String> {
        let Ok(repo) = git2::Repository::open_bare(&self.repo_full) else {
            return vec![];
        };
        let Ok(reference) = repo.find_reference(&format!("refs/heads/{}", self.branch)) else {
            return vec![];
        };
        let Ok(commit) = reference.peel_to_commit() else {
            return vec![];
        };
        let Ok(root) = commit.tree() else {
            return vec![];
        };
        let tree = match root
            .get_path(std::path::Path::new(dir))
            .and_then(|e| repo.find_tree(e.id()))
        {
            Ok(t) => t,
            Err(_) => return vec![],
        };
        tree.iter()
            .filter_map(|e| e.name().map(str::to_string))
            .collect()
    }
}

fn require_write(caller: &McpCaller) -> Result<(), ToolFailure> {
    caller.require_account()
}

fn arg_user(args: &Value, caller: &McpCaller) -> Result<String, ToolFailure> {
    let user = args
        .get("user")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| caller.user.clone());
    if let Some(acct) = &caller.account {
        if !user.eq_ignore_ascii_case(acct) {
            return Err(other(format!("a paired device writes as its account ({acct}); user {user:?} is not allowed")));
        }
    }
    if !taste::valid_key(&user, 40) {
        return Err(other(format!("bad user key {user:?}")));
    }
    Ok(user)
}

fn candidates_arg(args: &Value) -> Result<Vec<String>, ToolFailure> {
    let arr = args
        .get("candidates")
        .and_then(|v| v.as_array())
        .ok_or_else(|| other("candidates must be an array of <repo>:<id> refs"))?;
    Ok(arr
        .iter()
        .map(|v| v.as_str().unwrap_or_default().to_string())
        .collect())
}

fn filter_options(args: &Value) -> FilterOptions {
    let d = FilterOptions::default();
    let pick = |k: &str, dv: u8| {
        args.get(k)
            .and_then(|v| v.as_u64())
            .filter(|n| (1..=5).contains(n))
            .map(|n| n as u8)
            .unwrap_or(dv)
    };
    FilterOptions {
        like_stars: pick("likeStars", d.like_stars),
        dislike_stars: pick("dislikeStars", d.dislike_stars),
        threshold: args
            .get("threshold")
            .and_then(|v| v.as_f64())
            .filter(|t| t.is_finite() && (0.0..=taste::MAX_THRESHOLD).contains(t)),
    }
}

pub fn taste_read(state: &AppState, repo: &str, branch: &str, op: &str, args: &Value, caller: &McpCaller) -> ToolResult {
    let store = GitStore {
        repo_full: state.repo_path.join(format!("{repo}.git")),
        branch: branch.to_string(),
    };
    match op {
        "list_taste" => {
            let user = arg_user(args, caller)?;
            let kind = args.get("kind").and_then(|v| v.as_str()).unwrap_or("playlists");
            if caller.gateway_grant.as_ref().is_some_and(|grant| grant.scope == "music.playlists.write")
                && kind != "playlists"
            {
                return Err(other("insufficient scope for this taste view"));
            }
            match kind {
                "playlists" => Ok(list_playlists(&store, &user)),
                "profile" => Ok(read_profile(&store, &user).to_json()),
                "feedback" => {
                    let target = args
                        .get("repo")
                        .and_then(|v| v.as_str())
                        .filter(|r| taste::valid_key(r, 40))
                        .ok_or_else(|| other("feedback needs repo (e.g. clevos-music)"))?;
                    let limit = args
                        .get("limit")
                        .and_then(|v| v.as_u64())
                        .map(|n| n.clamp(1, 5000) as usize)
                        .unwrap_or(1000);
                    Ok(list_feedback(&store, &user, target, limit))
                }
                other_kind => Err(other(format!("kind must be playlists, feedback or profile (got {other_kind})"))),
            }
        }
        "get_filter_context" => {
            let user = arg_user(args, caller)?;
            let candidates = candidates_arg(args)?;
            let pool = args.get("pool").and_then(|v| v.as_bool()).unwrap_or(false);
            Ok(build_filter_context(&store, &user, &candidates, pool, filter_options(args))?)
        }
        "apply_filter" => {
            let user = arg_user(args, caller)?;
            let candidates = candidates_arg(args)?;
            let profile = read_profile(&store, &user);
            let preset = args
                .get("preset")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| profile.filter_preset.clone());
            if !taste::valid_key(&preset, 64) {
                return Err(other(format!("bad preset name {preset:?}")));
            }
            // Profile rules are untrusted CleverScript; the gateway only runs inline rules when the
            // operator opts in. Clients evaluate their own inline rules locally.
            let inline = if std::env::var("RELAY_TASTE_ALLOW_INLINE_RULES").ok().as_deref() == Some("1") {
                profile.rules.clone()
            } else {
                None
            };
            let (source, label) = match inline {
                Some(src) => (src, "profile rules".to_string()),
                None => {
                    let path = format!("filter/presets/{preset}.cs");
                    let src = store
                        .read(&path)
                        .ok_or_else(|| other(format!("no such preset {preset:?} ({path} not found)")))?;
                    (src, format!("preset {preset}"))
                }
            };
            let wants_pool = source.contains("pool");
            let ctx = build_filter_context(&store, &user, &candidates, wants_pool, filter_options(args))?;
            let mut out = run_filter_rules(&source, &ctx)?;
            if let Some(o) = out.as_object_mut() {
                o.insert("rules".into(), json!(label));
                o.insert("user".into(), json!(user));
                o.insert("follows".into(), json!(profile.follows));
            }
            Ok(out)
        }
        other_op => Err(other(format!("unknown taste read op: {other_op}"))),
    }
}

/// New grants use a timestamped stable ID. Receipt trailers are committed atomically with the batch.
fn scoped_batch_receipt(user: &str, args: &Value, now: u64) -> Result<(u64, String, String), ToolFailure> {
    let id = args.get("batch_id").and_then(Value::as_str).unwrap_or_default();
    let Some((epoch, nonce)) = id.split_once('.') else { return Err(other("batch_id must be unix-seconds followed by a dot and 32 lowercase hex characters")) };
    let issued = epoch.parse::<u64>().map_err(|_| other("invalid batch_id timestamp"))?;
    if issued.to_string() != epoch || issued > now.saturating_add(60) || now.saturating_sub(issued) > 172800
        || nonce.len() != 32 || !nonce.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(other("invalid or expired batch_id"));
    }
    let prefix = format!("Relay-Music-Batch: {user}/{id} ");
    let digest = format!("{:x}", Sha256::digest(args.to_string().as_bytes()));
    Ok((issued.saturating_sub(60), prefix, digest))
}

fn find_batch_receipt(
    repo: &std::path::Path, branch: &str, since: u64, prefix: &str, digest: &str,
) -> Result<Option<String>, ToolFailure> {
    let repo = git2::Repository::open_bare(repo).map_err(|e| other(e.to_string()))?;
    let mut commit = repo.find_reference(&format!("refs/heads/{branch}"))
        .and_then(|r| r.peel_to_commit()).map_err(|e| other(e.to_string()))?;
    for _ in 0..4096 {
        if commit.time().seconds() < since as i64 {
            return Ok(None);
        }
        if let Some(previous) = commit.message().and_then(|m| m.lines().find_map(|line| line.strip_prefix(prefix))) {
            return if previous == digest { Ok(Some(commit.id().to_string())) }
                else { Err(other("batch_id was already used with different ratings")) };
        }
        if commit.parent_count() == 0 {
            return Ok(None);
        }
        commit = commit.parent(0).map_err(|e| other(e.to_string()))?;
    }
    Err(other("batch history is temporarily too large to check safely"))
}

const RATINGS_REPO: &str = "clevos-music-taste";

/// Accept the authenticated account's batch without advancing any Git refs.
fn queue_signed_feedback(
    root: &std::path::Path,
    store: &GitStore,
    repo: &str,
    branch: &str,
    args: &Value,
    caller: &McpCaller,
    now: u64,
) -> ToolResult {
    if repo != RATINGS_REPO || !caller.gateway_grant.as_ref().is_some_and(|grant| {
        grant.allows(repo, branch, "batch_feedback", "taste_write", "batch_feedback")
    }) {
        return Err(other("a scoped Music ratings grant is required"));
    }
    let user = arg_user(args, caller)?;
    let (_, _, digest) = scoped_batch_receipt(&user, args, now)?;
    let id = args["batch_id"].as_str().ok_or_else(|| other("batch_id is required"))?;
    let entries = &args["entries"];
    taste::validate_queued_feedback(entries)?;
    taste::plan_queued_feedback(&user, entries, store, now)?;
    let payload = entries.to_string();

    let queue_dir = root.join(".relay-music-feedback");
    let mut directory = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        directory.mode(0o700);
    }
    match directory.create(&queue_dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(other("ratings queue is unavailable")),
    }
    let metadata = std::fs::symlink_metadata(&queue_dir)
        .map_err(|_| other("ratings queue is unavailable"))?;
    if !metadata.is_dir() {
        return Err(other("ratings queue path must be a private directory"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(other("ratings queue directory permissions are too broad"));
        }
    }
    let mut db = rusqlite::Connection::open(queue_dir.join("queue.sqlite3"))
        .map_err(|_| other("ratings queue is unavailable"))?;
    db.busy_timeout(std::time::Duration::from_secs(3))
        .map_err(|_| other("ratings queue is unavailable"))?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS pending_feedback (
        sequence INTEGER PRIMARY KEY AUTOINCREMENT,
        repo TEXT NOT NULL, branch TEXT NOT NULL, account TEXT NOT NULL, batch_id TEXT NOT NULL,
        digest TEXT NOT NULL, entries TEXT NOT NULL, received_at INTEGER NOT NULL,
        published_commit TEXT,
        UNIQUE(repo, branch, account, batch_id)
    );").map_err(|_| other("ratings queue is unavailable"))?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|_| other("ratings queue is unavailable"))?;
    let existing = tx.query_row(
        "SELECT digest, published_commit FROM pending_feedback WHERE repo=?1 AND branch=?2 AND account=?3 AND batch_id=?4",
        rusqlite::params![repo, branch, user, id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
    );
    match existing {
        Ok((old_digest, published)) if old_digest == digest => {
            if let Some(commit) = published {
                return Ok(json!({"status":"published", "batch_id":id, "duplicate":true, "commit":commit}));
            }
            return Ok(json!({"status":"queued", "batch_id":id, "duplicate":true}));
        }
        Ok(_) => return Err(other("batch_id was already used with different ratings")),
        Err(rusqlite::Error::QueryReturnedNoRows) => {}
        Err(_) => return Err(other("ratings queue is unavailable")),
    }
    let pending: i64 = tx.query_row(
        "SELECT count(*) FROM pending_feedback WHERE repo=?1 AND branch=?2 AND account=?3 AND published_commit IS NULL",
        rusqlite::params![repo, branch, user], |row| row.get(0),
    ).map_err(|_| other("ratings queue is unavailable"))?;
    if pending >= 100 {
        return Err(other("this account has too many batches waiting for publication"));
    }
    tx.execute(
        "INSERT INTO pending_feedback (repo, branch, account, batch_id, digest, entries, received_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![repo, branch, user, id, digest, payload, now],
    ).and_then(|_| tx.commit()).map_err(|_| other("could not save the ratings batch"))?;
    Ok(json!({"status":"queued", "batch_id":id, "duplicate":false}))
}

fn playlist_tip(store: &GitStore, user: &str, op: &str, args: &Value) -> Result<Option<git2::Oid>, ToolFailure> {
    let Some(expected) = args.get("expected_revision") else { return Ok(None) };
    if !matches!(op, "save_playlist" | "delete_playlist") {
        return Err(other("expected_revision is only supported for playlist edits"));
    }
    let expected = expected.as_str()
        .filter(|value| value.is_empty() || value.len() == 64
            && value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
        .ok_or_else(|| other("expected_revision must be a playlist revision or an empty string for creation"))?;
    let slug = args.get("slug").and_then(Value::as_str).filter(|slug| taste::valid_key(slug, 64))
        .ok_or_else(|| other("invalid playlist slug"))?;
    let repo = git2::Repository::open_bare(&store.repo_full).map_err(|error| other(error.to_string()))?;
    let tip = repo.refname_to_id(&format!("refs/heads/{}", store.branch)).map_err(|error| other(error.to_string()))?;
    let tree = repo.find_commit(tip).and_then(|commit| commit.tree()).map_err(|error| other(error.to_string()))?;
    let path = taste::playlist_path(user, slug);
    let actual = match tree.get_path(std::path::Path::new(&path)) {
        Ok(entry) => repo.find_blob(entry.id()).map(|blob| taste::playlist_revision(blob.content()))
            .map_err(|error| other(error.to_string()))?,
        Err(error) if error.code() == git2::ErrorCode::NotFound => String::new(),
        Err(error) => return Err(other(error.to_string())),
    };
    if expected != actual || (actual.is_empty() && op == "delete_playlist") {
        return Err(ToolFailure::Other(RefAdvanced.into()));
    }
    Ok(Some(tip))
}

pub fn taste_write(state: &AppState, repo: &str, branch: &str, op: &str, args: &Value, caller: &McpCaller) -> ToolResult {
    require_write(caller)?;
    if caller.gateway_grant.is_some() {
        arg_user(args, caller)?;
    }
    let update = normalize_op(op, args)?;
    let store = GitStore {
        repo_full: state.repo_path.join(format!("{repo}.git")),
        branch: branch.to_string(),
    };
    let now = now_secs();
    if repo == RATINGS_REPO && op == "batch_feedback"
        && crate::git::catalog_requires_signed_history(&store.repo_full)
    {
        return queue_signed_feedback(&state.repo_path, &store, repo, branch, args, caller, now);
    }
    let limiter = CommitLimiter::for_repos_root(&state.repo_path);
    let _guard = TASTE_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let receipt = if caller.gateway_grant.is_some() {
        let (since, prefix, digest) = scoped_batch_receipt(&caller.user, args, now)?;
        if let Some(commit) = find_batch_receipt(&store.repo_full, branch, since, &prefix, &digest)? {
            return Ok(json!({"commit":commit, "branch":branch, "user":caller.user, "duplicate":true}));
        }
        Some(format!("{prefix}{digest}"))
    } else {
        None
    };
    if caller.gateway_grant.as_ref().is_some_and(|grant| grant.scope == "music.playlists.write")
        && args.get("expected_revision").is_none()
    {
        return Err(other("expected_revision is required"));
    }
    let expected_tip = playlist_tip(&store, &caller.user, op, args)?;
    if let Err(retry_after_secs) = limiter.check(repo, &caller.user, now) {
        return Err(ToolFailure::RateLimited { retry_after_secs });
    }
    let plan = plan_update(&caller.user, &update, &store, now)?;
    let changes: Vec<FileChange> = plan
        .changes
        .iter()
        .map(|(path, content)| FileChange {
            path: path.clone(),
            content: content.clone().map(String::into_bytes),
        })
        .collect();
    let message = receipt.map(|r| format!("{}\n\n{r}", plan.message)).unwrap_or(plan.message);
    let (commit, branch) = if expected_tip.is_some() {
        write_files_to_repo_at_tip(
            state, repo, branch, &changes, &message, caller.account.as_deref(), expected_tip,
        )?
    } else {
        write_files_to_repo_as(state, repo, branch, &changes, &message, caller.account.as_deref())?
    };
    limiter
        .record(repo, &caller.user, now)
        .map_err(|e| ToolFailure::Other(anyhow::anyhow!("commit {commit} written but limiter state failed: {e}")))?;
    Ok(json!({
        "commit": commit,
        "branch": branch,
        "user": caller.user,
        "files": changes.len(),
        "feedbackWritten": plan.feedback_written,
        "feedbackCleared": plan.feedback_cleared,
        "playlistsSaved": plan.playlists_saved,
        "playlistsDeleted": plan.playlists_deleted,
        "profileUpdated": plan.profile_updated,
        "nextCommitAfter": iso_utc(now + limiter.min_interval_secs()),
    }))
}

// ------------------------------------------------------------------ music: add_track

fn meta_quote(s: &str) -> String {
    let clean: String = s
        .chars()
        .filter(|c| *c >= ' ' && *c != '\u{7f}' && !('\u{80}'..='\u{9f}').contains(c))
        .collect();
    format!("\"{}\"", clean.replace('\\', "\\\\").replace('"', "\\\""))
}

fn digits(s: &str) -> Option<u64> {
    let d: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    d.parse().ok().filter(|n| *n >= 1)
}

/// Create one track with a permanent id: `meta.yaml` (with `id:`) and the advanced
/// `catalog/next_id` go into the same commit. Repos with `catalog/id_source` take the site number
/// (e.g. `ocr_id: OCR00776` -> 776) when it is free; otherwise the next id is allocated.
pub fn music_add_track(state: &AppState, repo: &str, branch: &str, args: &Value, caller: &McpCaller) -> ToolResult {
    caller.require_role(repo, crate::access::RepoRole::Write)?;
    let obj = args.as_object().ok_or_else(|| other("arguments must be an object"))?;
    let get = |k: &str| obj.get(k).and_then(|v| v.as_str()).map(str::trim).unwrap_or("");
    let title = get("title");
    if title.is_empty() || title.chars().count() > 300 {
        return Err(other("title is required (max 300 chars)"));
    }
    let ocr_id = get("ocr_id");
    if !ocr_id.is_empty() && !(ocr_id.len() == 8 && ocr_id.starts_with("OCR") && digits(ocr_id).is_some()) {
        return Err(other("ocr_id must look like OCR00776"));
    }
    let youtube_id = get("youtube_id");
    let key = if !get("key").is_empty() {
        get("key").to_string()
    } else if !youtube_id.is_empty() {
        youtube_id.to_string()
    } else if !ocr_id.is_empty() {
        format!("ocr-{ocr_id}")
    } else {
        return Err(other("key is required (or youtube_id / ocr_id to derive it)"));
    };
    if key.len() > 80 || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(other("key may only contain letters, digits, - and _ (max 80)"));
    }

    let repo_full = state.repo_path.join(format!("{repo}.git"));
    let store = GitStore {
        repo_full: repo_full.clone(),
        branch: branch.to_string(),
    };
    let _guard = TASTE_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let meta_path = format!("data/{key}/meta.yaml");
    if store.read(&meta_path).is_some() {
        return Err(other(format!("{meta_path} already exists; ids are permanent, edit it instead")));
    }
    let next_id = store
        .read("catalog/next_id")
        .and_then(|t| t.trim().parse::<u64>().ok())
        .filter(|n| *n >= 1)
        .ok_or_else(|| other("catalog/next_id is missing; backfill ids first (assign-ids.py)"))?;
    let source_field = store.read("catalog/id_source").map(|t| t.trim().to_string()).filter(|s| !s.is_empty());
    let id_in_use = |n: u64| -> bool {
        crate::git::search_plugins::run_plugin_ordered(
            crate::git::search_plugins::PLUGIN_SQLITE,
            &repo_full,
            branch,
            "index",
            Some(&json!({ "id": n.to_string() })),
            None,
            Some(1),
            crate::git::sqlite_index::QueryOrder::default(),
        )
        .map(|rows| !rows.is_empty())
        .unwrap_or(false)
    };
    let site = source_field
        .as_deref()
        .and_then(|f| obj.get(f).and_then(|v| v.as_str()))
        .and_then(digits)
        .filter(|n| !id_in_use(*n));
    let id = site.unwrap_or(next_id);
    if id < 1 {
        return Err(other("allocated id must be >= 1"));
    }
    let new_next = next_id.max(id + 1);

    let content_kind = if get("content_kind").is_empty() { "track" } else { get("content_kind") };
    let mut lines = vec![
        format!("id: {id}"),
        format!("title: {}", meta_quote(title)),
        format!("artist: {}", meta_quote(get("artist"))),
        format!("album: {}", meta_quote(get("album"))),
        format!("duration_ms: {}", obj.get("duration_ms").and_then(|v| v.as_u64()).unwrap_or(0)),
        format!("content_kind: {}", meta_quote(content_kind)),
    ];
    for k in ["availability", "shelf", "source", "path", "origin", "content_sha256", "ipfs", "youtube_id", "ocr_id", "playlists", "account_labels"] {
        let v = get(k);
        if !v.is_empty() || matches!(k, "availability" | "shelf" | "source" | "path" | "content_sha256" | "ipfs" | "youtube_id" | "playlists") {
            lines.push(format!("{k}: {}", meta_quote(v)));
        }
    }
    if !get("album_artist").is_empty() {
        lines.push(format!("album_artist: {}", meta_quote(get("album_artist"))));
    }
    for field in ["disc", "track", "year"] {
        if let Some(value) = obj.get(field).and_then(Value::as_u64) {
            lines.push(format!("{field}: {value}"));
        }
    }
    let meta = lines.join("\n") + "\n";
    let changes = vec![
        FileChange { path: meta_path.clone(), content: Some(meta.into_bytes()) },
        FileChange { path: "catalog/next_id".into(), content: Some(format!("{new_next}\n").into_bytes()) },
    ];
    let message = format!("feat(catalog): add {repo}:{id} {title}");
    let (commit, branch) = write_files_to_repo_as(state, repo, branch, &changes, &message, caller.account.as_deref())?;
    Ok(json!({
        "commit": commit,
        "branch": branch,
        "ref": format!("{repo}:{id}"),
        "id": id,
        "key": key,
        "path": meta_path,
        "nextId": new_next,
        "siteId": site.is_some(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;

    #[test]
    fn staging_playlist_grant_is_limited_to_list_and_conditional_save() {
        let grant = GatewayGrant {
            active: true, account: "clevertree".into(), repo: "clevos-music-taste".into(),
            branch: "main".into(), tool: String::new(),
            tools: vec!["list_taste".into(), "save_playlist".into(), "delete_playlist".into(), "batch_feedback".into()],
            scope: "music.playlists.write".into(),
        };
        assert!(grant.allows("clevos-music-taste", "main", "list_taste", "taste_read", "list_taste"));
        assert!(grant.allows("clevos-music-taste", "main", "save_playlist", "taste_write", "save_playlist"));
        assert!(!grant.allows("clevos-music-taste", "main", "delete_playlist", "taste_write", "delete_playlist"));
        assert!(!grant.allows("clevos-music-taste", "main", "batch_feedback", "taste_write", "batch_feedback"));
        assert!(!grant.allows("clevos-music-taste", "other", "save_playlist", "taste_write", "save_playlist"));
        assert!(!grant.allows("clevos-music", "main", "save_playlist", "taste_write", "save_playlist"));
    }


    #[test]
    #[serial_test::serial]
    fn caller_needs_the_exact_token() {
        // Env is process-global; this test owns RELAY_MCP_WRITE_TOKEN.
        std::env::set_var("RELAY_MCP_WRITE_TOKEN", "s3cret");
        let mut h = HeaderMap::new();
        h.insert("authorization", "Bearer s3cret".parse().unwrap());
        h.insert("x-relay-user", "alice".parse().unwrap());
        let c = McpCaller::from_headers(&h);
        assert!(c.authorized);
        assert_eq!(c.user, "alice");

        let mut bad = HeaderMap::new();
        bad.insert("authorization", "Bearer nope".parse().unwrap());
        let c = McpCaller::from_headers(&bad);
        assert!(!c.authorized);
        assert_eq!(c.user, "house");
        assert!(!McpCaller::from_headers(&HeaderMap::new()).authorized);

        std::env::remove_var("RELAY_MCP_WRITE_TOKEN");
        let mut h = HeaderMap::new();
        h.insert("authorization", "Bearer ".parse().unwrap());
        assert!(!McpCaller::from_headers(&h).authorized, "empty token must never authorize");
    }

    #[test]
    fn music_import_grant_cannot_write_to_other_repos_or_use_add_track() {
        let grant = GatewayGrant {
            active: true, account: "owner".into(), repo: "clevos-music".into(), branch: "main".into(),
            tool: String::new(), tools: vec!["music_import_batch".into(), "add_track".into()],
            scope: "music.import.write".into(),
        };
        assert!(grant.allows("clevos-music", "main", "music_import_batch", "music_import", "music_import_batch"));
        assert!(!grant.allows("clevos-music-taste", "main", "music_import_batch", "music_import", "music_import_batch"));
        assert!(!grant.allows("clevos-music", "side", "music_import_batch", "music_import", "music_import_batch"));
        assert!(!grant.allows("clevos-music", "main", "add_track", "music_add_track", "add_track"));
    }

    #[test]
    fn meta_quote_strips_controls_and_escapes() {
        assert_eq!(meta_quote("a\"b\\c\nd"), "\"a\\\"b\\\\cd\"");
    }

    #[test]
    fn digits_reads_site_numbers() {
        assert_eq!(digits("OCR00776"), Some(776));
        assert_eq!(digits("OCR00000"), None);
        assert_eq!(digits("x"), None);
    }

    // ---- end to end against real bare repos built from the content checkouts next to this crate.

    use crate::types::ServeContext;
    use git2::{Repository, Signature};
    use serial_test::serial;
    use std::path::Path;

    fn state_for(root: &Path) -> AppState {
        AppState {
            repo_path: root.to_path_buf(),
            serve_context: ServeContext::BareFleet,
            static_paths: Vec::new(),
            node_fqdn: Some("test.local".to_string()),
            relay_server_id: None,
            authorized_repos: None,
            parked_domains: None,
            features_manifest: None,
            git_ensure_bare_enabled: true,
            web_assets_repo: None,
            web_assets_branch: "release".to_string(),
        }
    }

    fn insert_path(repo: &Repository, tree: Option<git2::Oid>, comps: &[&str], blob: git2::Oid) -> git2::Oid {
        let base = tree.map(|o| repo.find_tree(o).unwrap());
        let mut tb = repo.treebuilder(base.as_ref()).unwrap();
        if comps.len() == 1 {
            tb.insert(comps[0], blob, 0o100644).unwrap();
        } else {
            let sub = base
                .as_ref()
                .and_then(|t| t.get_name(comps[0]))
                .map(|e| e.id());
            let new_sub = insert_path(repo, sub, &comps[1..], blob);
            tb.insert(comps[0], new_sub, 0o040000).unwrap();
        }
        tb.write().unwrap()
    }

    fn init_repo(root: &Path, name: &str, files: &[(String, Vec<u8>)]) {
        let repo = Repository::init_bare(root.join(format!("{name}.git"))).unwrap();
        let mut tree = None;
        for (path, bytes) in files {
            let blob = repo.blob(bytes).unwrap();
            let comps: Vec<&str> = path.split('/').collect();
            tree = Some(insert_path(&repo, tree, &comps, blob));
        }
        let sig = Signature::now("t", "t@t").unwrap();
        let tree = repo.find_tree(tree.unwrap()).unwrap();
        repo.commit(Some("refs/heads/main"), &sig, &sig, "init", &tree, &[]).unwrap();
    }

    fn checkout_files(dir: &Path, keep: &dyn Fn(&str) -> bool) -> Option<Vec<(String, Vec<u8>)>> {
        if !dir.is_dir() {
            return None;
        }
        let mut out = vec![];
        fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let path = e.path();
                let name = e.file_name().to_string_lossy().to_string();
                if name == ".git" {
                    continue;
                }
                if path.is_dir() {
                    walk(base, &path, out);
                } else {
                    let rel = path.strip_prefix(base).unwrap().to_string_lossy().replace('\\', "/");
                    out.push((rel, std::fs::read(&path).unwrap()));
                }
            }
        }
        walk(dir, dir, &mut out);
        out.retain(|(p, _)| keep(p));
        Some(out)
    }

    fn tip_file(root: &Path, repo: &str, path: &str) -> Option<String> {
        GitStore { repo_full: root.join(format!("{repo}.git")), branch: "main".into() }.read(path)
    }

    fn authorized(user: &str) -> McpCaller {
        McpCaller { user: user.into(), authorized: true, bearer: "t".into(), ..McpCaller::anonymous() }
    }

    #[test]
    #[serial]
    fn playlist_revision_prevents_overwriting_a_newer_order() {
        let temp = tempfile::tempdir().unwrap();
        let repo = "clevos-music-taste";
        init_repo(temp.path(), repo, &[(
            ".relay.yaml".into(),
            b"git:\n  branchRules:\n    default:\n      requireSigned: false\n      allowUnsigned: true\n".to_vec(),
        )]);
        let state = state_for(temp.path());
        let caller = authorized("house");
        let store = GitStore { repo_full: temp.path().join(format!("{repo}.git")), branch: "main".into() };
        let create = json!({"slug":"fixture","name":"Fixture","tracks":["clevos-music:1","clevos-music:2"],"expected_revision":""});
        assert!(taste_write(&state, repo, "main", "save_playlist", &create, &McpCaller::anonymous()).is_err());
        let revision = playlist_tip(&store, "house", "save_playlist", &create).unwrap().unwrap();

        let files = [FileChange {
            path: taste::playlist_path("house", "fixture"),
            content: Some(taste::Playlist { name: "Fixture".into(), tracks: vec!["clevos-music:1".into(), "clevos-music:2".into()], ..Default::default() }.to_yaml().into_bytes()),
        }];
        write_files_to_repo_at_tip(&state, repo, "main", &files, "Create test playlist", None, Some(revision)).unwrap();
        assert!(matches!(playlist_tip(&store, "house", "save_playlist", &create),
            Err(ToolFailure::Other(error)) if error.downcast_ref::<RefAdvanced>().is_some()));
        let listed = list_playlists(&store, "house");
        let old = listed["playlists"][0]["revision"].as_str().unwrap();
        let reorder = json!({"slug":"fixture","name":"Fixture","tracks":["clevos-music:2","clevos-music:1"],"expected_revision":old});
        let tip = playlist_tip(&store, &caller.user, "save_playlist", &reorder).unwrap().unwrap();
        let edits = [FileChange {
            path: taste::playlist_path("house", "fixture"),
            content: Some(taste::Playlist { name: "Fixture".into(), tracks: vec!["clevos-music:2".into(), "clevos-music:1".into()], ..Default::default() }.to_yaml().into_bytes()),
        }];
        write_files_to_repo_at_tip(&state, repo, "main", &edits, "Reorder test playlist", None, Some(tip)).unwrap();
        assert!(matches!(playlist_tip(&store, "house", "save_playlist", &reorder),
            Err(ToolFailure::Other(error)) if error.downcast_ref::<RefAdvanced>().is_some()));
        let stale_write = write_files_to_repo_at_tip(&state, repo, "main", &files, "Stale test edit", None, Some(tip));
        assert!(stale_write.unwrap_err().downcast_ref::<RefAdvanced>().is_some());
        assert_eq!(list_playlists(&store, "house")["playlists"][0]["tracks"], reorder["tracks"]);
    }

    #[test]
    #[serial]
    fn song_config_publishes_once_and_rejects_stale_or_wrong_scope() {
        use super::super::mcp_song_config as song;
        let tmp = tempfile::tempdir().unwrap();
        let permissions = tmp.path().join("permissions.json");
        std::fs::write(&permissions, r#"{"schema":"relay.permissions.v1","users":{"fixture":{"grants":["fleet.manage"]}}}"#).unwrap();
        let previous = std::env::var_os("RELAY_PERMISSIONS_PATH");
        struct Restore(Option<std::ffi::OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                if let Some(value) = &self.0 { std::env::set_var("RELAY_PERMISSIONS_PATH", value); }
                else { std::env::remove_var("RELAY_PERMISSIONS_PATH"); }
            }
        }
        let _restore = Restore(previous);
        std::env::set_var("RELAY_PERMISSIONS_PATH", &permissions);
        let source = "a".repeat(64);
        init_repo(tmp.path(), song::REPO, &[
            (".relay.yaml".into(), b"git:\n  branchRules:\n    default:\n      requireSigned: false\n      allowUnsigned: true\n".to_vec()),
            ("data/fixture/meta.yaml".into(), format!("id: 1\ntitle: Fixture\npath: fixture.spc\ncontent_sha256: {source}\n").into_bytes()),
            ("data/fixture/fixture.spc".into(), b"fixture sentinel asset".to_vec()),
        ]);
        let state = state_for(tmp.path());
        let mut request = json!({"key":"fixture","track_id":1});
        let anonymous = McpCaller::anonymous();
        let before = song::call(&state, song::READ, &request, &anonymous).unwrap();
        request["expected_revision"] = before["revision"].clone();
        request["metadata"] = json!({"title":"Updated","genres":["Fixture"]});
        let rule = json!({"version":1,"revision":1,"id":"fixture-voice","status":"draft","spc_sha256":source,
            "brr_sha256":"b".repeat(64),"slot":2,"voice":8,"cents":-15,"evidence":"synthetic"});
        request["tuning"] = json!({
            "target_a4_hz":437.8,"source_sha256":source,"corrections":[rule],
            "reference":{"source_a4_hz":439.0,"final_a4_hz":437.8,
                "reference_method":"requested","reference_support_samples":2,"reference_total_samples":3}
        });
        request["chip_timing"] = json!({"source_sha256":source,"subsong":0,"end_ms":90_000,"fade_ms":3_000});
        assert_eq!(song::call(&state, song::UPDATE, &request, &anonymous).unwrap_err().to_string(), "authorization_required");
        let mut caller = McpCaller::anonymous();
        let grant = |scope: &str| GatewayGrant {
            active: true, account: "fixture".into(), repo: song::REPO.into(), branch: song::BRANCH.into(),
            tool: String::new(), tools: vec![song::READ.into(), song::UPDATE.into()], scope: scope.into(),
        };
        caller.apply_gateway_grant(song::REPO, grant("music.import.write"));
        assert_eq!(song::call(&state, song::UPDATE, &request, &caller).unwrap_err().to_string(), "authorization_required");
        caller.apply_gateway_grant(song::REPO, grant("music.song-config.write"));
        let result = song::call(&state, song::UPDATE, &request, &caller).unwrap();
        assert_eq!(result["metadata"]["title"], "Updated");
        assert_eq!(result["tuning"], request["tuning"]);
        let read = song::call(&state, song::READ, &json!({"key":"fixture","track_id":1}), &anonymous).unwrap();
        assert_eq!(read["tuning"], request["tuning"]);
        assert_eq!(read["chip_timing"], request["chip_timing"]);
        assert_eq!(read["revision"], result["revision"]);
        assert_ne!(result["revision"], before["revision"]);
        assert_eq!(song::call(&state, song::UPDATE, &request, &caller).unwrap_err().to_string(), "song_revision_conflict");
        let repo = Repository::open_bare(tmp.path().join(format!("{}.git", song::REPO))).unwrap();
        let tip = repo.find_reference("refs/heads/main").unwrap().peel_to_commit().unwrap();
        let change = FileChange {
            path: "data/fixture/meta.yaml".into(),
            content: Some(b"id: 1\ntitle: Stale edit\n".to_vec()),
        };
        let stale = crate::handlers::write::write_files_to_repo_at_tip(
            &state, song::REPO, song::BRANCH, &[change], "stale update", caller.account.as_deref(),
            Some(tip.parent_id(0).unwrap()),
        ).unwrap_err();
        assert!(stale.downcast_ref::<crate::handlers::write::RefAdvanced>().is_some());
        assert_eq!(repo.refname_to_id("refs/heads/main").unwrap(), tip.id());
        assert_eq!(tip_file(tmp.path(), song::REPO, "data/fixture/fixture.spc").unwrap(), "fixture sentinel asset");
    }

    #[test]
    fn signed_feedback_intake_queues_without_a_git_write() {
        let temp = tempfile::tempdir().unwrap();
        let name = RATINGS_REPO;
        init_repo(temp.path(), name, &[("README.md".into(), b"fixture".to_vec())]);
        let store = GitStore { repo_full: temp.path().join(format!("{name}.git")), branch: "main".into() };
        let repo = Repository::open_bare(&store.repo_full).unwrap();
        let tip = repo.refname_to_id("refs/heads/main").unwrap();
        let mut caller = McpCaller::anonymous();
        caller.apply_gateway_grant(name, GatewayGrant {
            active: true, account: "fixture".into(), repo: name.into(), branch: "main".into(),
            tool: "batch_feedback".into(), tools: vec![], scope: "music.ratings.write".into(),
        });
        let now = now_secs();
        let args = json!({
            "batch_id": format!("{now}.0123456789abcdef0123456789abcdef"),
            "entries": [{"ref":"clevos-music:9","thumb":"down"}],
        });
        let queue = |branch, args, caller| queue_signed_feedback(temp.path(), &store, name, branch, args, caller, now);
        let anonymous = McpCaller::anonymous();
        assert!(queue("main", &args, &anonymous).is_err());
        assert!(queue("other", &args, &caller).is_err());
        assert_eq!(queue("main", &args, &caller).unwrap()["status"], "queued");
        assert_eq!(queue("main", &args, &caller).unwrap()["duplicate"], true);
        let mut different = args.clone();
        different["entries"][0]["thumb"] = json!("up");
        assert!(queue("main", &different, &caller).is_err());
        let mut private = args.clone();
        private["entries"][0]["listening_seconds"] = json!(600);
        assert!(queue("main", &private, &caller).is_err());
        let db = rusqlite::Connection::open(temp.path().join(".relay-music-feedback/queue.sqlite3")).unwrap();
        db.execute("UPDATE pending_feedback SET published_commit=?1", [tip.to_string()]).unwrap();
        let retry = queue("main", &args, &caller).unwrap();
        assert_eq!(retry["status"], "published");
        assert_eq!(retry["commit"], tip.to_string());
        assert!(queue("main", &different, &caller).is_err());
        assert_eq!(repo.refname_to_id("refs/heads/main").unwrap(), tip);
    }

    #[test]
    fn scoped_ratings_batch_retries_keep_original_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let name = "clevos-music-taste";
        init_repo(tmp.path(), name, &[(".relay.yaml".into(),
            b"git:\n  branchRules:\n    default:\n      requireSigned: false\n      allowUnsigned: true\n".to_vec())]);
        let mut caller = McpCaller { user: "untrusted-header".into(), ..McpCaller::anonymous() };
        caller.apply_gateway_grant(name, GatewayGrant {
            active: true, account: "fixture".into(), repo: name.into(), branch: "main".into(),
            tool: "batch_feedback".into(), tools: vec![], scope: "music.ratings.write".into(),
        });
        let scope = caller.gateway_grant.as_ref().unwrap();
        assert!(scope.allows(name, "main", "batch_feedback", "taste_write", "batch_feedback"));
        assert!(!scope.allows(name, "side-branch", "batch_feedback", "taste_write", "batch_feedback"));
        assert!(!scope.allows("clevos-music", "main", "add_track", "music_add_track", "add_track"));
        assert!(!scope.allows(name, "main", "batch_feedback", "taste_write", "set_feedback"));
        let batch_id = format!("{}.0123456789abcdef0123456789abcdef", now_secs());
        let valid = json!({
            "batch_id": batch_id, "entries": [{"ref":"clevos-music:9", "thumb":"up", "stars":5}],
        });
        let state = state_for(tmp.path());
        let first = taste_write(&state, name, "main", "batch_feedback", &valid, &caller).unwrap();
        let replay = taste_write(&state, name, "main", "batch_feedback", &valid, &caller).unwrap();
        assert_eq!(first["commit"], replay["commit"]);
        assert_eq!(replay["duplicate"], true);
        assert_eq!(first["user"], "fixture");
        let mut different = valid.clone();
        different["entries"][0]["stars"] = json!(4);
        assert!(taste_write(&state, name, "main", "batch_feedback", &different, &caller).is_err());
        let mut other_user = valid.clone();
        other_user["user"] = json!("someone-else");
        assert!(taste_write(&state, name, "main", "batch_feedback", &other_user, &caller).is_err());
        let bare = Repository::open_bare(tmp.path().join(format!("{name}.git"))).unwrap();
        assert_eq!(bare.find_reference("refs/heads/main").unwrap().peel_to_commit().unwrap().id().to_string(), first["commit"].as_str().unwrap());
        assert!(tip_file(tmp.path(), name, "data/users/fixture/feedback/clevos-music/9.yaml").is_some());
    }

    #[test]
    #[serial]
    fn taste_batch_commits_once_then_rate_limits() {
        let taste_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../clevos-music-taste");
        let Some(files) = checkout_files(&taste_dir, &|p| !p.starts_with("data/users/house/feedback/") || p.ends_with(".gitkeep")) else { return };
        std::env::set_var("RELAY_MCP_WRITE_TOKEN", "t");
        std::env::set_var("RELAY_TASTE_MIN_COMMIT_INTERVAL_SECS", "3600");
        let tmp = tempfile::tempdir().unwrap();
        init_repo(tmp.path(), "clevos-music-taste", &files);
        let state = state_for(tmp.path());
        let repo = "clevos-music-taste";

        // Unauthorized and token-less callers cannot write.
        let denied = taste_write(&state, repo, "main", "set_feedback", &json!({"ref": "clevos-music:1", "thumb": "up"}), &McpCaller::anonymous());
        assert!(matches!(denied, Err(ToolFailure::Other(_))));

        let batch = json!({"entries": [
            {"ref": "clevos-music:1", "thumb": "up", "stars": 5, "review": "so good: \"wow\""},
            {"ref": "clevos-ocremix:776", "thumb": "down"},
        ]});
        let ok = taste_write(&state, repo, "main", "batch_feedback", &batch, &authorized("house"));
        let ok = match ok { Ok(v) => v, Err(ToolFailure::Other(e)) => panic!("write failed: {e:#}"), Err(_) => panic!("rate limited early") };
        assert_eq!(ok["files"], 2);
        let body = tip_file(tmp.path(), repo, "data/users/house/feedback/clevos-music/1.yaml").expect("feedback file committed");
        assert!(body.contains("thumb: up") && body.contains("stars: 5"));
        assert!(tip_file(tmp.path(), repo, "data/users/house/feedback/clevos-ocremix/776.yaml").is_some());

        // Exactly one commit landed for the whole batch.
        let git = Repository::open_bare(tmp.path().join(format!("{repo}.git"))).unwrap();
        let head = git.find_reference("refs/heads/main").unwrap().peel_to_commit().unwrap();
        assert_eq!(head.parent_count(), 1);
        assert_eq!(head.summary(), Some("feat(taste): house: 2 feedback"));

        // A second write inside the hour is refused and leaves the tip alone.
        let again = taste_write(&state, repo, "main", "set_feedback", &json!({"ref": "clevos-music:2", "thumb": "up"}), &authorized("house"));
        match again {
            Err(ToolFailure::RateLimited { retry_after_secs }) => assert!(retry_after_secs > 3500 && retry_after_secs <= 3600),
            other => panic!("expected rate limit, got {other:?}"),
        }
        assert_eq!(git.find_reference("refs/heads/main").unwrap().peel_to_commit().unwrap().id(), head.id());
        // Another user is not blocked by house's commit.
        let alice = taste_write(&state, repo, "main", "set_feedback", &json!({"ref": "clevos-music:2", "stars": 3}), &authorized("alice"));
        assert!(alice.is_ok(), "{alice:?}");
        assert!(tip_file(tmp.path(), repo, "data/users/alice/feedback/clevos-music/2.yaml").is_some());

        // Reads see the committed data.
        let listed = taste_read(&state, repo, "main", "list_taste", &json!({"kind": "feedback", "repo": "clevos-music"}), &McpCaller::anonymous()).unwrap();
        assert_eq!(listed["feedback"][0]["ref"], "clevos-music:1");

        // A hook-invalid write never commits and does not use up the hour.
        std::env::set_var("RELAY_TASTE_MIN_COMMIT_INTERVAL_SECS", "0");
        let tip = git.find_reference("refs/heads/main").unwrap().peel_to_commit().unwrap().id();
        let bad = taste_write(&state, repo, "main", "save_playlist", &json!({"slug": "x", "name": "X", "tracks": ["nope"]}), &authorized("house"));
        assert!(matches!(bad, Err(ToolFailure::Other(_))));
        assert_eq!(git.find_reference("refs/heads/main").unwrap().peel_to_commit().unwrap().id(), tip);

        // Interval 0 lets a user write back to back; deleting and re-saving playlists works.
        let pl = taste_write(&state, repo, "main", "save_playlist", &json!({"slug": "late-night", "name": "Late night", "tracks": ["clevos-music:1"]}), &authorized("house"));
        assert!(pl.is_ok(), "{pl:?}");
        let del = taste_write(&state, repo, "main", "delete_playlist", &json!({"slug": "late-night"}), &authorized("house"));
        assert!(del.is_ok(), "{del:?}");
        assert!(tip_file(tmp.path(), repo, "data/users/house/playlists/late-night.yaml").is_none());
        std::env::remove_var("RELAY_MCP_WRITE_TOKEN");
        std::env::remove_var("RELAY_TASTE_MIN_COMMIT_INTERVAL_SECS");
    }

    #[test]
    #[serial]
    fn add_track_allocates_permanent_ids_and_site_numbers() {
        let music = Path::new(env!("CARGO_MANIFEST_DIR")).join("../clevos-music");
        let Some(mut files) = checkout_files(&music, &|p| p == ".relay.yaml" || p == "search.yaml" || p.starts_with("hooks/server/")) else { return };
        if files.is_empty() { return; }
        files.push(("catalog/next_id".into(), b"5\n".to_vec()));
        files.push(("data/old/meta.yaml".into(), b"id: 4\ntitle: \"Old\"\n".to_vec()));
        std::env::set_var("RELAY_MCP_WRITE_TOKEN", "t");
        let tmp = tempfile::tempdir().unwrap();
        init_repo(tmp.path(), "clevos-music", &files);
        let mut ocr_files = files.clone();
        ocr_files.push(("catalog/id_source".into(), b"ocr_id\n".to_vec()));
        init_repo(tmp.path(), "clevos-ocremix", &ocr_files);
        let state = state_for(tmp.path());

        let denied = music_add_track(&state, "clevos-music", "main", &json!({"title": "T", "key": "k1"}), &McpCaller::anonymous());
        assert!(matches!(denied, Err(ToolFailure::Other(_))));

        let a = music_add_track(&state, "clevos-music", "main", &json!({"title": "New \"song\"", "artist": "Me", "youtube_id": "abcdefghijk"}), &authorized("house")).expect("add ok");
        assert_eq!((a["ref"].as_str(), a["id"].as_u64()), (Some("clevos-music:5"), Some(5)));
        assert_eq!(tip_file(tmp.path(), "clevos-music", "catalog/next_id").unwrap().trim(), "6");
        let meta = tip_file(tmp.path(), "clevos-music", "data/abcdefghijk/meta.yaml").unwrap();
        assert!(meta.starts_with("id: 5\n") && meta.contains("title: \"New \\\"song\\\"\""), "{meta}");
        let b = music_add_track(&state, "clevos-music", "main", &json!({"title": "Second", "key": "k2"}), &authorized("house")).unwrap();
        assert_eq!(b["id"], 6);
        // Keys are never overwritten.
        assert!(music_add_track(&state, "clevos-music", "main", &json!({"title": "Dup", "key": "k2"}), &authorized("house")).is_err());

        // Site-numbered repo: OCR00776 -> id 776 and next_id jumps past it; a plain add continues after.
        let o = music_add_track(&state, "clevos-ocremix", "main", &json!({"title": "Journey", "ocr_id": "OCR00776", "availability": "mirror"}), &authorized("house")).expect("ocr add");
        assert_eq!((o["id"].as_u64(), o["siteId"].as_bool()), (Some(776), Some(true)));
        assert_eq!(o["key"], "ocr-OCR00776");
        assert_eq!(tip_file(tmp.path(), "clevos-ocremix", "catalog/next_id").unwrap().trim(), "777");
        let low = music_add_track(&state, "clevos-ocremix", "main", &json!({"title": "Low", "ocr_id": "OCR00007"}), &authorized("house")).unwrap();
        assert_eq!(low["id"], 7);
        assert_eq!(tip_file(tmp.path(), "clevos-ocremix", "catalog/next_id").unwrap().trim(), "777");
        let plain = music_add_track(&state, "clevos-ocremix", "main", &json!({"title": "Plain", "key": "plain"}), &authorized("house")).unwrap();
        assert_eq!(plain["id"], 777);
        std::env::remove_var("RELAY_MCP_WRITE_TOKEN");
    }

    #[test]
    #[serial]
    fn a_signed_device_request_acts_as_its_account_and_roles_gate_repo_writes() {
        use ring::signature::{Ed25519KeyPair, KeyPair};
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("CLEVOS_DEVICES_STATE_PATH", dir.path().join("devices.json"));
        std::env::remove_var("RELAY_MCP_WRITE_TOKEN");
        let kp = Ed25519KeyPair::from_seed_unchecked(&[9u8; 32]).unwrap();
        let pk = base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, kp.public_key().as_ref());
        let mut store = crate::device_auth::DeviceStore::open(dir.path().join("devices.json"));
        let (code, _) = store.start_pair(&pk, "test phone").unwrap();
        assert!(matches!(store.approve_pair(&code, "Alice"), crate::device_auth::PairApproval::Approved { .. }));
        let key_id = store.list(Some("alice"))[0].key_id.clone();

        let body = br#"{"jsonrpc":"2.0"}"#;
        let ts = crate::clevos_auth::now_secs() as i64;
        let sign = |nonce: &str, path: &str| {
            let sig = kp.sign(crate::device_auth::canonical("POST", path, body, ts, nonce).as_bytes());
            format!(r#"Relay-Sig keyId="{key_id}", ts="{ts}", nonce="{nonce}", sig="{}""#, base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, sig.as_ref()))
        };
        let mut h = HeaderMap::new();
        h.insert("authorization", sign("n1", "/api/mcp/clevos-music").parse().unwrap());
        h.insert("x-relay-user", "mallory".parse().unwrap());
        let c = McpCaller::from_request(&h, "POST", "/api/mcp/clevos-music", body);
        assert_eq!(c.account.as_deref(), Some("alice"));
        assert_eq!(c.user, "alice", "the header cannot choose the user");
        assert!(c.require_account().is_ok());
        assert!(arg_user(&json!({"user": "mallory"}), &c).is_err(), "cannot write as someone else");
        assert!(arg_user(&json!({}), &c).is_ok());

        // The same signature on another path, or replayed, is refused and grants nothing.
        let other_path = McpCaller::from_request(&h, "POST", "/api/mcp/other", body);
        assert!(other_path.account.is_none() && other_path.require_account().is_err());
        let replay = McpCaller::from_request(&h, "POST", "/api/mcp/clevos-music", body);
        assert!(replay.account.is_none() && replay.auth_error.is_some());

        // Repo writes need a role: alice is only a reader of an unlisted repo.
        let alice = McpCaller { account: Some("alice".into()), ..McpCaller::anonymous() };
        assert!(alice.require_role("no-such-repo", crate::access::RepoRole::Write).is_err());
        let anon = McpCaller::anonymous();
        assert!(anon.require_role("clevos-music", crate::access::RepoRole::Write).is_err());
        std::env::remove_var("CLEVOS_DEVICES_STATE_PATH");
    }
}
