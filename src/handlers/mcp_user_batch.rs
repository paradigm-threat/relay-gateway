//! Generic per-user batch writes (`via: user_batch`) and reads (`via: user_read`).
//! Contract: `docs/USER_BATCH.md`. Same machinery as `taste_write`: one unsigned commit per call,
//! per-user hourly limiter (`429 Retry-After`), process-wide write lock, repo hook validation.

use crate::git::repo::read_file_from_repo;
use crate::handlers::mcp_taste::{constant_time_eq, GitStore, McpCaller, ToolFailure};
use crate::handlers::write::{write_files_to_repo, write_files_to_repo_as, FileChange};
use crate::taste::{iso_utc, now_secs, CommitLimiter, TasteStore, TASTE_WRITE_LOCK};
use crate::types::AppState;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::Path;

type ToolResult = Result<Value, ToolFailure>;

fn other(msg: impl Into<String>) -> ToolFailure {
    ToolFailure::Other(anyhow::anyhow!(msg.into()))
}

const MAX_DEPTH: usize = 5;
const MAX_KEYS: usize = 256;
const MAX_STRING: usize = 400;
const DEFAULT_ITEM_BYTES: usize = 65_536;
const DEFAULT_MAX_ITEMS: usize = 8;

#[derive(Debug, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct CollectionDef {
    /// Repo path template with `{user}` and (for arrays) `{id}`.
    pub path: String,
    /// Item field supplying `{id}`.
    #[serde(default)]
    pub id: Option<String>,
    /// `date` (YYYY-MM-DD) or `slug`.
    #[serde(default)]
    pub id_kind: Option<String>,
    /// `replace` (default) or `shallow`.
    #[serde(default)]
    pub merge: Option<String>,
    /// Field incremented on each rewrite of an existing file.
    #[serde(default)]
    pub counter: Option<String>,
    #[serde(default)]
    pub require: Vec<String>,
    #[serde(default)]
    pub max_items: Option<usize>,
    #[serde(default)]
    pub max_item_bytes: Option<usize>,
    /// Keep the newest N ids under the collection directory.
    #[serde(default)]
    pub retain: Option<usize>,
    /// One object instead of an array.
    #[serde(default)]
    pub single: bool,
}

#[derive(Debug, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct UserBatchConfig {
    /// `uuid` | `slug` (default).
    #[serde(default)]
    pub user: Option<String>,
    /// Env var holding the write token (default `RELAY_MCP_WRITE_TOKEN`).
    #[serde(default)]
    pub token_env: Option<String>,
    #[serde(default)]
    pub min_interval_secs: Option<u64>,
    #[serde(default)]
    pub new_users_per_hour: Option<u64>,
    /// Built-in analyzer run in the same commit (`quizgate_readiness`).
    #[serde(default)]
    pub analyzer: Option<String>,
    /// Branch override (default: the repo's default branch).
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub collections: BTreeMap<String, CollectionDef>,
    /// `user_read`: name -> path template.
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    /// `user_read`: name -> directory template (lists newest-first day files).
    #[serde(default)]
    pub lists: BTreeMap<String, String>,
}

// ------------------------------------------------------------------ validation

pub fn valid_uuid_v4(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, c) in b.iter().enumerate() {
        let ok = match i {
            8 | 13 | 18 | 23 => *c == b'-',
            14 => *c == b'4',
            19 => matches!(*c, b'8' | b'9' | b'a' | b'b'),
            _ => c.is_ascii_digit() || (b'a'..=b'f').contains(c),
        };
        if !ok {
            return false;
        }
    }
    true
}

fn valid_user(kind: Option<&str>, user: &str) -> bool {
    match kind {
        Some("uuid") => valid_uuid_v4(user),
        _ => crate::taste::valid_key(user, 40),
    }
}

fn valid_date(s: &str) -> bool {
    let Some(c) = Regex::new(r"^(\d{4})-(\d{2})-(\d{2})$").unwrap().captures(s) else {
        return false;
    };
    let m: u32 = c[2].parse().unwrap_or(0);
    let d: u32 = c[3].parse().unwrap_or(0);
    (1..=12).contains(&m) && (1..=31).contains(&d) && c[1].parse::<u32>().map(|y| y >= 2000).unwrap_or(false)
}

fn valid_id(kind: Option<&str>, id: &str) -> bool {
    match kind {
        Some("date") => valid_date(id),
        _ => crate::taste::valid_key(id, 64),
    }
}

/// Depth / width / string bounds so a hostile client cannot bloat the tip.
pub fn bounded_json(v: &Value, depth: usize) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err("json too deep".into());
    }
    match v {
        Value::String(s) if s.chars().count() > MAX_STRING => Err("string too long".into()),
        Value::Number(n) if n.as_f64().map(|f| !f.is_finite()).unwrap_or(true) => Err("bad number".into()),
        Value::Array(a) => {
            if a.len() > MAX_KEYS {
                return Err("array too wide".into());
            }
            a.iter().try_for_each(|x| bounded_json(x, depth + 1))
        }
        Value::Object(o) => {
            if o.len() > MAX_KEYS {
                return Err("object too wide".into());
            }
            o.iter().try_for_each(|(k, x)| {
                if k.chars().count() > 128 {
                    return Err("key too long".to_string());
                }
                bounded_json(x, depth + 1)
            })
        }
        _ => Ok(()),
    }
}

fn expand(template: &str, user: &str, id: Option<&str>) -> String {
    let t = template.replace("{user}", user);
    match id {
        Some(id) => t.replace("{id}", id),
        None => t,
    }
}

// ------------------------------------------------------------------ planning

#[derive(Debug, Default)]
pub struct BatchPlan {
    /// `(path, Some(content) | None = delete)`.
    pub changes: Vec<(String, Option<String>)>,
    pub message: String,
    pub items: usize,
    pub pruned: usize,
    pub ids: Vec<String>,
}

fn merge_shallow(existing: Option<Value>, incoming: &Map<String, Value>) -> Map<String, Value> {
    let mut base = existing.and_then(|v| v.as_object().cloned()).unwrap_or_default();
    for (k, v) in incoming {
        base.insert(k.clone(), v.clone());
    }
    base
}

fn to_text(v: &Value) -> String {
    let mut s = serde_json::to_string_pretty(v).unwrap_or_else(|_| "{}".into());
    s.push('\n');
    s
}

/// Pure planner over a [`TasteStore`] so it is testable without git.
pub fn plan_batch(
    cfg: &UserBatchConfig,
    tool: &str,
    user: &str,
    args: &Value,
    store: &dyn TasteStore,
    now_ms: u64,
) -> Result<BatchPlan, ToolFailure> {
    if !valid_user(cfg.user.as_deref(), user) {
        return Err(other(format!("invalid X-Relay-User for {tool}")));
    }
    let mut plan = BatchPlan::default();
    for (arg, col) in &cfg.collections {
        let Some(raw) = args.get(arg).filter(|v| !v.is_null()) else {
            continue;
        };
        let max_bytes = col.max_item_bytes.unwrap_or(DEFAULT_ITEM_BYTES);
        let items: Vec<&Value> = if col.single {
            vec![raw]
        } else {
            let arr = raw.as_array().ok_or_else(|| other(format!("{arg} must be an array")))?;
            let cap = col.max_items.unwrap_or(DEFAULT_MAX_ITEMS);
            if arr.len() > cap {
                return Err(other(format!("{arg}: at most {cap} items per call")));
            }
            arr.iter().collect()
        };
        // Later duplicates win.
        let mut by_path: BTreeMap<String, (Option<String>, &Value)> = BTreeMap::new();
        for item in items {
            let obj = item.as_object().ok_or_else(|| other(format!("{arg}: items must be objects")))?;
            if serde_json::to_vec(item).map(|b| b.len()).unwrap_or(usize::MAX) > max_bytes {
                return Err(other(format!("{arg}: item exceeds {max_bytes} bytes")));
            }
            bounded_json(item, 0).map_err(|e| other(format!("{arg}: {e}")))?;
            for field in &col.require {
                if !obj.contains_key(field) {
                    return Err(other(format!("{arg}: missing required field {field}")));
                }
            }
            let id = if col.single {
                None
            } else {
                let field = col.id.as_deref().ok_or_else(|| other(format!("{arg}: collection has no id field")))?;
                let id = obj
                    .get(field)
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| other(format!("{arg}: item needs string field {field}")))?;
                if !valid_id(col.id_kind.as_deref(), id) {
                    return Err(other(format!("{arg}: invalid {field} {id:?}")));
                }
                Some(id.to_string())
            };
            let path = expand(&col.path, user, id.as_deref());
            by_path.insert(path, (id, item));
        }
        for (path, (id, item)) in by_path {
            let obj = item.as_object().unwrap();
            let existing = store.read(&path).and_then(|t| serde_json::from_str::<Value>(&t).ok());
            let had = existing.is_some();
            let prev_counter = col
                .counter
                .as_deref()
                .and_then(|c| existing.as_ref().and_then(|e| e.get(c)).and_then(|v| v.as_u64()))
                .unwrap_or(0);
            let mut out = if col.merge.as_deref() == Some("shallow") {
                merge_shallow(existing, obj)
            } else {
                obj.clone()
            };
            if let Some(c) = col.counter.as_deref() {
                out.insert(c.to_string(), json!(if had { prev_counter + 1 } else { 1 }));
            }
            out.insert("updated_at_ms".into(), json!(now_ms));
            let text = to_text(&Value::Object(out));
            if text.len() > max_bytes.saturating_mul(2) {
                return Err(other(format!("{arg}: merged file exceeds size cap")));
            }
            plan.changes.push((path, Some(text)));
            plan.items += 1;
            if let Some(id) = id {
                plan.ids.push(id);
            }
        }
        // Retention for array collections.
        if let (Some(keep), false) = (col.retain, col.single) {
            let sample = expand(&col.path, user, Some("X"));
            if let Some((dir, file)) = sample.rsplit_once('/') {
                let ext = file.strip_prefix('X').unwrap_or(".json").to_string();
                let staged: std::collections::HashSet<String> = plan.changes.iter().map(|(p, _)| p.clone()).collect();
                let mut ids: Vec<String> = store
                    .list(dir)
                    .into_iter()
                    .filter_map(|n| n.strip_suffix(ext.as_str()).map(str::to_string))
                    .collect();
                for (p, _) in &plan.changes {
                    if let Some(rest) = p.strip_prefix(&format!("{dir}/")) {
                        if let Some(id) = rest.strip_suffix(ext.as_str()) {
                            if !ids.iter().any(|i| i == id) {
                                ids.push(id.to_string());
                            }
                        }
                    }
                }
                ids.sort();
                ids.dedup();
                if ids.len() > keep {
                    for id in &ids[..ids.len() - keep] {
                        let p = format!("{dir}/{id}{ext}");
                        if !staged.contains(&p) {
                            plan.changes.push((p, None));
                            plan.pruned += 1;
                        }
                    }
                }
            }
        }
    }
    if plan.changes.is_empty() {
        return Err(other("nothing to write: pass at least one declared collection"));
    }
    plan.message = format!(
        "feat(batch): {user}: {} item{}{}",
        plan.items,
        if plan.items == 1 { "" } else { "s" },
        if plan.pruned > 0 { format!(", pruned {}", plan.pruned) } else { String::new() }
    );
    Ok(plan)
}

/// Run the configured analyzer and stage its files in the same commit.
fn run_analyzer(
    cfg: &UserBatchConfig,
    user: &str,
    store: &dyn TasteStore,
    plan: &mut BatchPlan,
    now_ms: u64,
) -> Result<(), ToolFailure> {
    match cfg.analyzer.as_deref() {
        None | Some("") => Ok(()),
        Some("quizgate_readiness") => {
            let days_col = cfg
                .collections
                .get("days")
                .ok_or_else(|| other("quizgate_readiness needs a `days` collection"))?;
            let sample = expand(&days_col.path, user, Some("X"));
            let (dir, file) = sample.rsplit_once('/').ok_or_else(|| other("bad days path"))?;
            let ext = file.strip_prefix('X').unwrap_or(".json");
            let mut ids: Vec<String> = store
                .list(dir)
                .into_iter()
                .filter_map(|n| n.strip_suffix(ext).map(str::to_string))
                .collect();
            for (p, c) in &plan.changes {
                if let Some(id) = p.strip_prefix(&format!("{dir}/")).and_then(|r| r.strip_suffix(ext)) {
                    if c.is_some() {
                        ids.push(id.to_string());
                    } else {
                        ids.retain(|i| i != id);
                    }
                }
            }
            ids.sort();
            ids.dedup();
            ids.reverse();
            let mut days = vec![];
            for id in ids.into_iter().take(crate::user_analysis::ANALYSIS_WINDOW_DAYS) {
                let p = format!("{dir}/{id}{ext}");
                let staged = plan.changes.iter().find(|(sp, _)| *sp == p).and_then(|(_, c)| c.clone());
                let text = staged.or_else(|| store.read(&p));
                if let Some(v) = text.and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
                    days.push((id, v));
                }
            }
            let profile = store
                .read(&format!("users/{user}/profile.json"))
                .and_then(|t| serde_json::from_str::<Value>(&t).ok());
            let analysis = crate::user_analysis::quizgate_readiness(user, &days, profile.as_ref(), now_ms);
            plan.changes
                .push((format!("users/{user}/analysis.json"), Some(to_text(&analysis))));
            Ok(())
        }
        Some(other_name) => Err(other(format!("unknown analyzer {other_name}"))),
    }
}

// ------------------------------------------------------------------ auth + limits

fn require_write(cfg: &UserBatchConfig, caller: &McpCaller) -> Result<(), ToolFailure> {
    // A paired device acts as its account; the per-repo token stays as the legacy fallback.
    if caller.account.is_some() {
        return Ok(());
    }
    let env = cfg.token_env.as_deref().unwrap_or("RELAY_MCP_WRITE_TOKEN");
    let token = std::env::var(env).unwrap_or_default();
    if token.is_empty() {
        return Err(other(format!("writes are disabled on this gateway (set {env})")));
    }
    if !constant_time_eq(token.as_bytes(), caller.bearer.as_bytes()) {
        return Err(other("write access denied: send Authorization: Bearer <write token>"));
    }
    Ok(())
}

/// The QuizGate authority owns installation retirement. Only its legacy telemetry
/// writer consults this local socket, after normal authentication.
fn check_quizgate_upload(repo: &str, tool: &str, user: &str, socket: Option<&Path>) -> Result<(), ToolFailure> {
    if repo != "quizgate-users" || tool != "batch_stats" {
        return Ok(());
    }
    let Some(path) = socket else {
        return Ok(());
    };
    if !valid_uuid_v4(user) {
        return Err(other("invalid user key"));
    }
    match quizgate_upload_allowed(path, user) {
        Ok(true) => Ok(()),
        Ok(false) => Err(other("device_retired_or_managed")),
        Err(_) => Err(ToolFailure::RateLimited { retry_after_secs: 60 }),
    }
}

#[cfg(unix)]
fn quizgate_upload_allowed(path: &Path, user: &str) -> std::io::Result<bool> {
    use std::io::{Read, Write};
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    let mut socket = UnixStream::connect(path)?;
    let timeout = Some(Duration::from_millis(500));
    socket.set_read_timeout(timeout)?;
    socket.set_write_timeout(timeout)?;
    socket.write_all(user.as_bytes())?;
    socket.shutdown(Shutdown::Write)?;
    let mut response = Vec::with_capacity(2);
    socket.take(2).read_to_end(&mut response)?;
    match response.as_slice() {
        b"1" => Ok(true),
        b"0" => Ok(false),
        _ => Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid QuizGate policy reply")),
    }
}

#[cfg(not(unix))]
fn quizgate_upload_allowed(_path: &Path, _user: &str) -> std::io::Result<bool> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "QuizGate policy requires a Unix socket"))
}

/// Hour-bucket counter of first-ever users per repo.
struct NewUserLimiter {
    path: std::path::PathBuf,
    per_hour: u64,
}

impl NewUserLimiter {
    fn load(&self) -> Map<String, Value> {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
    }

    fn check(&self, key: &str, now: u64) -> Result<(), u64> {
        let hour = now / 3600;
        let state = self.load();
        let slot = state.get(key).cloned().unwrap_or(json!({}));
        let same = slot.get("hour").and_then(|v| v.as_u64()) == Some(hour);
        let count = if same { slot.get("count").and_then(|v| v.as_u64()).unwrap_or(0) } else { 0 };
        if count >= self.per_hour {
            Err((hour + 1) * 3600 - now)
        } else {
            Ok(())
        }
    }

    fn record(&self, key: &str, now: u64) -> std::io::Result<()> {
        let hour = now / 3600;
        let mut state = self.load();
        let slot = state.get(key).cloned().unwrap_or(json!({}));
        let same = slot.get("hour").and_then(|v| v.as_u64()) == Some(hour);
        let count = if same { slot.get("count").and_then(|v| v.as_u64()).unwrap_or(0) } else { 0 };
        state.insert(key.to_string(), json!({"hour": hour, "count": count + 1}));
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&Value::Object(state))?)?;
        std::fs::rename(tmp, &self.path)
    }
}

fn limiter_for(root: &Path, cfg: &UserBatchConfig) -> CommitLimiter {
    CommitLimiter::new(root.join(".user-batch-commits.json"), cfg.min_interval_secs.unwrap_or(3600))
}

// ------------------------------------------------------------------ tool entry points

pub fn user_batch(
    state: &AppState,
    repo: &str,
    default_branch: &str,
    tool: &str,
    cfg: &UserBatchConfig,
    args: &Value,
    caller: &McpCaller,
) -> ToolResult {
    require_write(cfg, caller)?;
    let branch = cfg.branch.as_deref().unwrap_or(default_branch).to_string();
    let user = caller.user.clone();
    let store = GitStore {
        repo_full: state.repo_path.join(format!("{repo}.git")),
        branch: branch.clone(),
    };
    let limiter = limiter_for(&state.repo_path, cfg);
    let interval = limiter.min_interval_secs();
    let limiter_key = format!("{repo}:{tool}");
    let new_users = cfg.new_users_per_hour.map(|per_hour| NewUserLimiter {
        path: state.repo_path.join(".user-batch-newusers.json"),
        per_hour,
    });
    let _guard = TASTE_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let now = now_secs();
    if interval > 0 {
        if let Err(retry_after_secs) = limiter.check(&limiter_key, &user, now) {
            return Err(ToolFailure::RateLimited { retry_after_secs });
        }
    }
    let is_new_user = new_users.is_some() && store.list(&format!("users/{user}")).is_empty();
    if is_new_user {
        if let Some(l) = &new_users {
            if let Err(retry_after_secs) = l.check(repo, now) {
                return Err(ToolFailure::RateLimited { retry_after_secs });
            }
        }
    }
    let now_ms = now * 1000;
    let mut plan = plan_batch(cfg, tool, &user, args, &store, now_ms)?;
    run_analyzer(cfg, &user, &store, &mut plan, now_ms)?;
    let changes: Vec<FileChange> = plan
        .changes
        .iter()
        .map(|(path, content)| FileChange {
            path: path.clone(),
            content: content.clone().map(String::into_bytes),
        })
        .collect();
    let retirement_socket = std::env::var_os("RELAY_QUIZGATE_RETIREMENT_SOCKET");
    check_quizgate_upload(repo, tool, &user, retirement_socket.as_deref().map(Path::new))?;
    let (commit, branch) = write_files_to_repo_as(state, repo, &branch, &changes, &plan.message, caller.account.as_deref())?;
    if interval > 0 {
        limiter.record(&limiter_key, &user, now).map_err(|e| {
            ToolFailure::Other(anyhow::anyhow!("commit {commit} written but limiter state failed: {e}"))
        })?;
    }
    if is_new_user {
        if let Some(l) = &new_users {
            let _ = l.record(repo, now);
        }
    }
    Ok(json!({
        "commit": commit,
        "branch": branch,
        "user": user,
        "files": changes.len(),
        "items": plan.items,
        "ids": plan.ids,
        "pruned": plan.pruned,
        "analysis": cfg.analyzer.is_some(),
        "nextCommitAfter": iso_utc(now + interval),
    }))
}

/// Capability read: the caller names a user key and only that user's paths are read.
pub fn user_read(
    state: &AppState,
    repo: &str,
    default_branch: &str,
    cfg: &UserBatchConfig,
    args: &Value,
    caller: &McpCaller,
) -> ToolResult {
    let user = args
        .get("user")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| caller.user.clone());
    if !valid_user(cfg.user.as_deref(), &user) {
        return Err(other("invalid user key"));
    }
    let branch = cfg.branch.as_deref().unwrap_or(default_branch).to_string();
    let repo_full = state.repo_path.join(format!("{repo}.git"));
    let kind = args.get("kind").and_then(|v| v.as_str()).unwrap_or("profile");
    if let Some(tpl) = cfg.files.get(kind) {
        let path = expand(tpl, &user, None);
        let value = read_file_from_repo(&repo_full, &branch, &path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        return Ok(json!({ "user": user, "kind": kind, "found": value.is_some(), "data": value }));
    }
    if let Some(tpl) = cfg.lists.get(kind) {
        let store = GitStore { repo_full: repo_full.clone(), branch: branch.clone() };
        let dir = expand(tpl, &user, None);
        let mut names: Vec<String> = store.list(&dir);
        names.sort();
        names.reverse();
        let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(14).clamp(1, 120) as usize;
        let from = args.get("from").and_then(|v| v.as_str()).unwrap_or("");
        let mut items = vec![];
        for n in names {
            let stem = n.strip_suffix(".json").unwrap_or(&n);
            if !from.is_empty() && stem < from {
                continue;
            }
            if let Some(v) = store.read(&format!("{dir}/{n}")).and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
                items.push(v);
            }
            if items.len() >= limit {
                break;
            }
        }
        return Ok(json!({ "user": user, "kind": kind, "count": items.len(), "items": items }));
    }
    Err(other(format!("unknown kind {kind}")))
}

pub fn schema_for(via: &str, cfg: &UserBatchConfig) -> Value {
    if via == "user_read" {
        let mut kinds: Vec<&String> = cfg.files.keys().chain(cfg.lists.keys()).collect();
        kinds.sort();
        return json!({
            "type": "object",
            "properties": {
                "user": { "type": "string", "description": "User key (defaults to X-Relay-User)" },
                "kind": { "type": "string", "enum": kinds },
                "limit": { "type": "integer", "minimum": 1, "maximum": 120 },
                "from": { "type": "string", "description": "Oldest id to include (lists)" }
            }
        });
    }
    let mut props = Map::new();
    for (name, col) in &cfg.collections {
        let item = json!({ "type": "object" });
        props.insert(
            name.clone(),
            if col.single {
                item
            } else {
                json!({ "type": "array", "maxItems": col.max_items.unwrap_or(DEFAULT_MAX_ITEMS), "items": item })
            },
        );
    }
    json!({ "type": "object", "properties": props })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ServeContext;
    use git2::{Repository, Signature};
    use serial_test::serial;
    use std::collections::HashMap;

    struct MemStore(HashMap<String, String>);
    impl TasteStore for MemStore {
        fn read(&self, path: &str) -> Option<String> {
            self.0.get(path).cloned()
        }
        fn list(&self, dir: &str) -> Vec<String> {
            let prefix = format!("{dir}/");
            self.0
                .keys()
                .filter_map(|k| k.strip_prefix(&prefix))
                .filter(|r| !r.contains('/'))
                .map(str::to_string)
                .collect()
        }
    }

    const UUID: &str = "123e4567-e89b-42d3-a456-426614174000";

    fn quiz_cfg() -> UserBatchConfig {
        serde_yaml::from_str(
            r#"
user: uuid
minIntervalSecs: 3600
newUsersPerHour: 2
analyzer: quizgate_readiness
collections:
  days:
    path: "users/{user}/days/{id}.json"
    id: day
    idKind: date
    merge: shallow
    counter: sync_count
    require: [today]
    maxItems: 8
    retain: 3
"#,
        )
        .unwrap()
    }

    #[test]
    #[cfg(unix)]
    fn quizgate_retirement_gate_checks_only_legacy_telemetry_and_fails_closed() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("policy.sock");
        assert!(check_quizgate_upload("music", "batch_stats", UUID, Some(&path)).is_ok());
        assert!(check_quizgate_upload("quizgate-users", "admin_put_profile", UUID, Some(&path)).is_ok());
        assert!(check_quizgate_upload("quizgate-users", "batch_stats", UUID, None).is_ok());
        assert!(matches!(
            check_quizgate_upload("quizgate-users", "batch_stats", UUID, Some(&path)),
            Err(ToolFailure::RateLimited { retry_after_secs: 60 })
        ));

        let listener = UnixListener::bind(&path).unwrap();
        let authority = std::thread::spawn(move || {
            for response in [b"1".as_slice(), b"0", b"1x"] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut user = String::new();
                stream.read_to_string(&mut user).unwrap();
                assert_eq!(user, UUID);
                stream.write_all(response).unwrap();
            }
        });
        let check = || check_quizgate_upload("quizgate-users", "batch_stats", UUID, Some(&path));
        assert!(check().is_ok());
        assert!(matches!(check(), Err(ToolFailure::Other(err)) if err.to_string() == "device_retired_or_managed"));
        assert!(matches!(check(), Err(ToolFailure::RateLimited { .. })));
        authority.join().unwrap();
    }

    #[test]
    fn uuid_v4_validation() {
        assert!(valid_uuid_v4(UUID));
        assert!(!valid_uuid_v4("123e4567-e89b-12d3-a456-426614174000")); // not v4
        assert!(!valid_uuid_v4("123E4567-E89B-42D3-A456-426614174000")); // uppercase
        assert!(!valid_uuid_v4("../../etc/passwd"));
        assert!(!valid_uuid_v4(""));
    }

    #[test]
    fn plan_merges_counts_and_prunes_old_days() {
        let mut files = HashMap::new();
        for d in ["2026-12-01", "2026-12-02", "2026-12-03"] {
            files.insert(format!("users/{UUID}/days/{d}.json"), "{\"today\":{}}".to_string());
        }
        files.insert(
            format!("users/{UUID}/days/2026-12-03.json"),
            "{\"today\":{\"asked\":1},\"schedule\":{\"ok\":true},\"sync_count\":2}".to_string(),
        );
        let store = MemStore(files);
        let args = json!({"days": [
            {"day": "2026-12-03", "today": {"asked": 9}},
            {"day": "2026-12-04", "today": {"asked": 1}},
        ]});
        let plan = plan_batch(&quiz_cfg(), "batch_stats", UUID, &args, &store, 7).unwrap();
        let merged: Value = serde_json::from_str(
            plan.changes
                .iter()
                .find(|(p, _)| p.ends_with("2026-12-03.json"))
                .and_then(|(_, c)| c.as_deref())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(merged["today"]["asked"], 9);
        assert_eq!(merged["schedule"]["ok"], true, "shallow merge keeps absent sections");
        assert_eq!(merged["sync_count"], 3);
        // 4 distinct days, retain 3 -> oldest deleted.
        assert!(plan.changes.iter().any(|(p, c)| p.ends_with("2026-12-01.json") && c.is_none()));
        assert_eq!(plan.pruned, 1);
    }

    #[test]
    fn plan_rejects_bad_input() {
        let store = MemStore(HashMap::new());
        let cfg = quiz_cfg();
        let bad_user = plan_batch(&cfg, "t", "../x", &json!({"days": []}), &store, 0);
        assert!(bad_user.is_err());
        for args in [
            json!({"days": [{"day": "../../x", "today": {}}]}),
            json!({"days": [{"day": "2026-13-40", "today": {}}]}),
            json!({"days": [{"day": "2026-12-01"}]}),
            json!({"days": "nope"}),
            json!({"days": [{"day": "2026-12-01", "today": {"a": "x".repeat(500)}}]}),
            json!({}),
        ] {
            assert!(plan_batch(&cfg, "t", UUID, &args, &store, 0).is_err(), "{args}");
        }
        let many: Vec<Value> = (1..=9).map(|d| json!({"day": format!("2026-12-{d:02}"), "today": {}})).collect();
        assert!(plan_batch(&cfg, "t", UUID, &json!({"days": many}), &store, 0).is_err());
    }

    #[test]
    fn analyzer_writes_proposal_in_same_plan() {
        let store = MemStore(HashMap::new());
        let cfg = quiz_cfg();
        let args = json!({"days": [{"day": "2026-12-20", "today": {"asked": 12, "right": 10, "wrong": 2, "skipped": 0, "first_try": 9, "missed": 1}}]});
        let mut plan = plan_batch(&cfg, "batch_stats", UUID, &args, &store, 1).unwrap();
        run_analyzer(&cfg, UUID, &store, &mut plan, 1).unwrap();
        let (_, content) = plan.changes.iter().find(|(p, _)| p.ends_with("/analysis.json")).unwrap();
        let a: Value = serde_json::from_str(content.as_deref().unwrap()).unwrap();
        assert_eq!(a["level_up"]["eligible"], true);
        assert_eq!(a["proposal"]["applied"], false);
        assert!(!plan.changes.iter().any(|(p, _)| p.ends_with("profile.json")));
    }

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

    fn init_repo(root: &Path, name: &str) {
        let repo = Repository::init_bare(root.join(format!("{name}.git"))).unwrap();
        let blob = repo
            .blob(b"git:\n  branchRules:\n    default:\n      requireSigned: false\n      allowUnsigned: true\n")
            .unwrap();
        let mut tb = repo.treebuilder(None).unwrap();
        tb.insert(".relay.yaml", blob, 0o100644).unwrap();
        let tree = repo.find_tree(tb.write().unwrap()).unwrap();
        let sig = Signature::now("t", "t@t").unwrap();
        repo.commit(Some("refs/heads/main"), &sig, &sig, "init", &tree, &[]).unwrap();
    }

    fn caller(user: &str, bearer: &str) -> McpCaller {
        McpCaller { user: user.into(), authorized: false, bearer: bearer.into(), ..McpCaller::anonymous() }
    }

    #[test]
    #[serial]
    fn end_to_end_one_commit_then_429_and_scoped_token() {
        std::env::set_var("RELAY_TEST_QG_TOKEN", "qg");
        std::env::set_var("RELAY_MCP_WRITE_TOKEN", "music-token");
        let mut cfg = quiz_cfg();
        cfg.token_env = Some("RELAY_TEST_QG_TOKEN".into());
        let tmp = tempfile::tempdir().unwrap();
        init_repo(tmp.path(), "quizgate-users");
        let state = state_for(tmp.path());
        let args = json!({"days": [{"day": "2026-12-20", "today": {"asked": 12, "right": 10, "wrong": 2, "skipped": 0, "first_try": 9, "missed": 1}}]});

        // The music token must not write QuizGate; no token must not either.
        let denied = user_batch(&state, "quizgate-users", "main", "batch_stats", &cfg, &args, &caller(UUID, "music-token"));
        assert!(matches!(denied, Err(ToolFailure::Other(_))));
        let denied = user_batch(&state, "quizgate-users", "main", "batch_stats", &cfg, &args, &caller(UUID, ""));
        assert!(matches!(denied, Err(ToolFailure::Other(_))));

        let ok = user_batch(&state, "quizgate-users", "main", "batch_stats", &cfg, &args, &caller(UUID, "qg"))
            .unwrap_or_else(|e| panic!("write failed: {e:?}"));
        assert_eq!(ok["items"], 1);
        let git = Repository::open_bare(tmp.path().join("quizgate-users.git")).unwrap();
        let head = git.find_reference("refs/heads/main").unwrap().peel_to_commit().unwrap();
        assert_eq!(head.parent_count(), 1, "exactly one new commit");

        let store = GitStore { repo_full: tmp.path().join("quizgate-users.git"), branch: "main".into() };
        let day: Value = serde_json::from_str(&store.read(&format!("users/{UUID}/days/2026-12-20.json")).unwrap()).unwrap();
        assert_eq!(day["sync_count"], 1);
        let analysis: Value = serde_json::from_str(&store.read(&format!("users/{UUID}/analysis.json")).unwrap()).unwrap();
        assert_eq!(analysis["proposal"]["applied"], false);

        // Second write inside the hour: 429 shape and the tip is untouched.
        match user_batch(&state, "quizgate-users", "main", "batch_stats", &cfg, &args, &caller(UUID, "qg")) {
            Err(ToolFailure::RateLimited { retry_after_secs }) => assert!(retry_after_secs > 3500 && retry_after_secs <= 3600),
            other => panic!("expected rate limit, got {other:?}"),
        }
        assert_eq!(git.find_reference("refs/heads/main").unwrap().peel_to_commit().unwrap().id(), head.id());

        // New-user cap: 2 per hour; the first user above used one slot.
        let u2 = "223e4567-e89b-42d3-a456-426614174000";
        let u3 = "323e4567-e89b-42d3-a456-426614174000";
        assert!(user_batch(&state, "quizgate-users", "main", "batch_stats", &cfg, &args, &caller(u2, "qg")).is_ok());
        assert!(matches!(
            user_batch(&state, "quizgate-users", "main", "batch_stats", &cfg, &args, &caller(u3, "qg")),
            Err(ToolFailure::RateLimited { .. })
        ));

        // Reads: capability by UUID.
        let read_cfg: UserBatchConfig = serde_yaml::from_str(
            "user: uuid\nfiles:\n  analysis: \"users/{user}/analysis.json\"\nlists:\n  days: \"users/{user}/days\"\n",
        )
        .unwrap();
        let a = user_read(&state, "quizgate-users", "main", &read_cfg, &json!({"user": UUID, "kind": "analysis"}), &caller("x", "")).unwrap();
        assert_eq!(a["found"], true);
        let d = user_read(&state, "quizgate-users", "main", &read_cfg, &json!({"user": UUID, "kind": "days"}), &caller("x", "")).unwrap();
        assert_eq!(d["count"], 1);
        assert!(user_read(&state, "quizgate-users", "main", &read_cfg, &json!({"user": "../x", "kind": "days"}), &caller("x", "")).is_err());

        std::env::remove_var("RELAY_TEST_QG_TOKEN");
        std::env::remove_var("RELAY_MCP_WRITE_TOKEN");
    }

    /// Runs the real QuizGate repo config + CleverScript hook (skipped when the checkout is absent).
    #[test]
    #[serial]
    fn quizgate_repo_config_and_hook_enforce_paths() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tablet/quizgate/data-plane/quizgate-users");
        let Ok(mcp_yaml) = std::fs::read_to_string(dir.join("mcp.yaml")) else { return };
        let manifest: crate::handlers::mcp::McpManifest = serde_yaml::from_str(&mcp_yaml).unwrap();
        let mut cfg = manifest.tools["batch_stats"].user_batch.clone().unwrap();
        assert_eq!(cfg.analyzer.as_deref(), Some("quizgate_readiness"));
        assert_eq!(manifest.tools["admin_put_profile"].user_batch.as_ref().unwrap().min_interval_secs, Some(0));
        cfg.branch = Some("main".into());
        cfg.token_env = Some("RELAY_TEST_QG_TOKEN".into());
        std::env::set_var("RELAY_TEST_QG_TOKEN", "qg");

        let tmp = tempfile::tempdir().unwrap();
        let repo = Repository::init_bare(tmp.path().join("quizgate-users.git")).unwrap();
        let mut tb = repo.treebuilder(None).unwrap();
        let relay = std::fs::read(dir.join(".relay.yaml")).unwrap();
        tb.insert(".relay.yaml", repo.blob(&relay).unwrap(), 0o100644).unwrap();
        let mut hooks = repo.treebuilder(None).unwrap();
        let mut server = repo.treebuilder(None).unwrap();
        for f in ["pre-commit.cs", "pre-receive.cs", "get.cs"] {
            let bytes = std::fs::read(dir.join("hooks/server").join(f)).unwrap();
            server.insert(f, repo.blob(&bytes).unwrap(), 0o100644).unwrap();
        }
        hooks.insert("server", server.write().unwrap(), 0o040000).unwrap();
        tb.insert("hooks", hooks.write().unwrap(), 0o040000).unwrap();
        let tree = repo.find_tree(tb.write().unwrap()).unwrap();
        let sig = Signature::now("t", "t@t").unwrap();
        repo.commit(Some("refs/heads/main"), &sig, &sig, "init", &tree, &[]).unwrap();

        let state = state_for(tmp.path());
        let args = json!({"days": [{"day": "2026-12-20", "today": {"asked": 6, "right": 6, "wrong": 0, "skipped": 0, "first_try": 6, "missed": 0}}]});
        let ok = user_batch(&state, "quizgate-users", "main", "batch_stats", &cfg, &args, &caller(UUID, "qg"));
        assert!(ok.is_ok(), "{ok:?}");

        // A stray path is refused by the hook even through the shared commit helper.
        let bad = write_files_to_repo(
            &state,
            "quizgate-users",
            "main",
            &[FileChange { path: "users/not-a-uuid/profile.json".into(), content: Some(b"{}".to_vec()) }],
            "bad",
        );
        assert!(bad.is_err(), "hook must reject non-uuid user dirs");
        let bad2 = write_files_to_repo(
            &state,
            "quizgate-users",
            "main",
            &[FileChange { path: format!("users/{UUID}/events.jsonl"), content: Some(b"{}".to_vec()) }],
            "bad",
        );
        assert!(bad2.is_err(), "hook must reject unexpected paths");
        std::env::remove_var("RELAY_TEST_QG_TOKEN");
    }
}
