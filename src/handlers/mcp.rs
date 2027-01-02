//! Streamable HTTP / JSON-RPC MCP adapter.
//! Search tools call [`crate::git::query::execute_search_outcome`] — no duplicate search stack.

use crate::git::index_policy;
use crate::git::query::{execute_search_limited, execute_search_outcome};
use crate::git::repo::{read_file_from_repo, read_relay_config};
use crate::git::sqlite_index;
use crate::handlers::mcp_music;
use crate::handlers::mcp_taste::{self, McpCaller, ToolFailure};
use crate::handlers::mcp_user_batch::{self, UserBatchConfig};
use crate::git::{get_branch_commit_info, open_repo};
use crate::types::AppState;
use crate::DEFAULT_BRANCH;
use axum::{
    extract::{Path as AxPath, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// Phantom-millennium interval used by paradigm-threat chronology (signed years).
const BLIP_SIGNED_START: i64 = -670;
const BLIP_SIGNED_END: i64 = 1053;

/// Default/max hits for MCP `via=query` search. Unbounded QUERY uses 10_000 and
/// will blow a Gemini/WebMCP context if the model omits `limit`.
const MCP_SEARCH_LIMIT_DEFAULT: usize = 20;
const MCP_SEARCH_LIMIT_MAX: usize = 50;

const MCP_SEARCH_SLIM_KEYS: &[&str] = &[
    "path",
    "_meta_dir",
    "id",
    "title",
    "_title",
    "md_path",
    "date",
    "start",
    "end",
    "keywords",
    "_keywords",
    "description",
    "summary",
    "content_kind",
    "type",
    "sort_key",
];

fn mcp_search_limit(arguments: &Value) -> usize {
    arguments
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|n| n.clamp(1, MCP_SEARCH_LIMIT_MAX as u64) as usize)
        .unwrap_or(MCP_SEARCH_LIMIT_DEFAULT)
}

fn slim_mcp_search_results(rows: Vec<Value>) -> Vec<Value> {
    rows.into_iter()
        .map(|row| {
            let Some(obj) = row.as_object() else {
                return row;
            };
            let mut m = Map::new();
            for k in MCP_SEARCH_SLIM_KEYS {
                if let Some(v) = obj.get(*k) {
                    m.insert((*k).to_string(), v.clone());
                }
            }
            if m.is_empty() {
                return row;
            }
            Value::Object(m)
        })
        .collect()
}

/// Accept a keyword string or an array of keyword strings. Reject other JSON
/// types so a model cannot dump the whole index by passing an object/array that
/// falls through to the unfiltered QUERY branch.
fn coerce_mcp_keyword_query(q: Option<&Value>) -> anyhow::Result<Value> {
    match q {
        Some(Value::String(s)) => {
            if s.trim().len() < 2 {
                anyhow::bail!("query must be at least 2 characters");
            }
            Ok(Value::String(s.clone()))
        }
        Some(Value::Array(a)) => {
            let parts: Vec<&str> = a.iter().filter_map(|v| v.as_str()).collect();
            let joined = parts.join(" ");
            if joined.trim().len() < 2 {
                anyhow::bail!("query must be a string or array of keyword strings (min 2 chars)");
            }
            Ok(Value::String(joined))
        }
        Some(_) => {
            anyhow::bail!("query must be a keyword string (e.g. \"iran\"), not an object or number")
        }
        None => anyhow::bail!("query is required"),
    }
}

fn keyword_and_stems(q: &str) -> Vec<String> {
    sqlite_index::collapse_prefix_redundant_terms(
        q.split_whitespace()
            .map(|t| {
                t.chars()
                    .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
                    .collect::<String>()
            })
            .filter(|t| !t.is_empty())
            .collect(),
    )
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct McpManifest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub tools: HashMap<String, McpToolDef>,
}

#[derive(Debug, Deserialize, Clone, Default)]
pub struct McpToolDef {
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    /// `query` | `git_read` | `json_match` | `events_lookup` | `research_status`
    /// | `taste_read` | `taste_write` | `music_add_track` | `user_batch` | `user_read`
    /// (`taste_write`, `music_add_track` and `user_batch` write to git).
    #[serde(default)]
    pub via: Option<String>,
    /// Operation name for `taste_read` / `taste_write` tools.
    #[serde(default)]
    pub op: Option<String>,
    #[serde(default)]
    pub collection: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    /// Optional JSON Schema object override for `tools/list`.
    #[serde(default, rename = "inputSchema")]
    pub input_schema: Option<Value>,
    /// Config for `user_batch` / `user_read` tools (see docs/USER_BATCH.md).
    #[serde(default, rename = "userBatch")]
    pub user_batch: Option<UserBatchConfig>,
}

fn load_manifest(repo_path: &std::path::PathBuf, branch: &str) -> McpManifest {
    let mut manifest = ["mcp.yaml", "hooks/server/mcp.yaml"].into_iter().find_map(|candidate| {
        let bytes = read_file_from_repo(repo_path, branch, candidate).ok()?;
        serde_yaml::from_slice::<McpManifest>(&bytes).ok()
    }).unwrap_or_else(default_manifest);
    if branch == super::mcp_song_config::BRANCH
        && repo_path.file_name().and_then(|name| name.to_str()) == Some("clevos-music.git")
    {
        for (op, write, description) in [
            (super::mcp_song_config::READ, false, "Read the current song metadata, tuning, and revision"),
            (super::mcp_song_config::UPDATE, true, "Publish metadata or a validated SPC tuning for an existing song"),
        ] {
            manifest.tools.insert(op.into(), McpToolDef {
                via: Some("music_song_config".into()),
                op: Some(op.into()),
                description: Some(description.into()),
                input_schema: Some(super::mcp_song_config::schema(write)),
                ..Default::default()
            });
        }
    }
    manifest
}

fn default_manifest() -> McpManifest {
    let mut tools = HashMap::new();
    tools.insert(
        "search_site".into(),
        McpToolDef {
            description: Some("Keyword search via Relay QUERY / sqlite plugin".into()),
            aliases: vec!["search".into()],
            via: Some("query".into()),
            collection: Some("index".into()),
            ..Default::default()
        },
    );
    tools.insert(
        "read_article".into(),
        McpToolDef {
            description: Some("Read a git blob by path".into()),
            aliases: vec!["fetch".into()],
            via: Some("git_read".into()),
            ..Default::default()
        },
    );
    McpManifest {
        name: Some("relay-repo".into()),
        version: Some("0.1.0".into()),
        tools,
    }
}

fn resolve_tool<'a>(manifest: &'a McpManifest, name: &'a str) -> Option<(&'a str, &'a McpToolDef)> {
    if let Some(def) = manifest.tools.get(name) {
        return Some((name, def));
    }
    for (canonical, def) in &manifest.tools {
        if def.aliases.iter().any(|a| a == name) {
            return Some((canonical.as_str(), def));
        }
    }
    None
}

fn is_write_via(via: &str) -> bool {
    matches!(via, "taste_write" | "music_add_track" | "user_batch")
}

fn feedback_entry_schema() -> Value {
    json!({
        "type": "object",
        "required": ["ref"],
        "properties": {
            "ref": { "type": "string", "description": "Song address <repo>:<id>, e.g. clevos-music:42" },
            "thumb": { "type": ["string", "null"], "enum": ["up", "down", null] },
            "stars": { "type": ["integer", "null"], "minimum": 1, "maximum": 5 },
            "review": { "type": ["string", "null"], "maxLength": 4000 }
        }
    })
}

fn schema_for_op(via: &str, op: &str) -> Value {
    let refs = json!({ "type": "array", "items": { "type": "string" }, "description": "<repo>:<id> refs" });
    match (via, op) {
        ("taste_read", "list_taste") => json!({
            "type": "object",
            "properties": {
                "user": { "type": "string" },
                "kind": { "type": "string", "enum": ["playlists", "feedback", "profile"], "default": "playlists" },
                "repo": { "type": "string", "description": "Required for kind=feedback" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 5000 }
            }
        }),
        ("taste_read", "get_filter_context") | ("taste_read", "apply_filter") => json!({
            "type": "object",
            "required": ["candidates"],
            "properties": {
                "user": { "type": "string" },
                "candidates": refs,
                "preset": { "type": "string" },
                "pool": { "type": "boolean" },
                "likeStars": { "type": "integer", "minimum": 1, "maximum": 5 },
                "dislikeStars": { "type": "integer", "minimum": 1, "maximum": 5 }
            }
        }),
        ("taste_write", "set_feedback") => feedback_entry_schema(),
        ("taste_write", "batch_feedback") => json!({
            "type": "object",
            "required": ["entries"],
            "properties": {
                "entries": { "type": "array", "maxItems": 2000, "items": feedback_entry_schema() },
                "batch_id": { "type": "string", "description": "Required for scoped ratings grants. Stable Unix seconds, a dot, and 32 lowercase hexadecimal digits." }
            }
        }),
        ("taste_write", "save_playlist") => json!({
            "type": "object",
            "required": ["slug", "name", "tracks"],
            "properties": {
                "slug": { "type": "string" },
                "name": { "type": "string" },
                "description": { "type": "string" },
                "expected_revision": { "type": "string", "description": "Revision from list_taste, or an empty string to create only" },
                "batch_id": { "type": "string", "description": "Stable batch id for a scoped mobile save" },
                "tracks": refs
            }
        }),
        ("taste_write", "delete_playlist") => json!({
            "type": "object",
            "required": ["slug"],
            "properties": {
                "slug": { "type": "string" },
                "expected_revision": { "type": "string", "description": "Revision from list_taste" }
            }
        }),
        ("taste_write", "set_filter_profile") => json!({
            "type": "object",
            "properties": {
                "enabled": { "type": "boolean" },
                "follows": { "type": "array", "items": { "type": "string" }, "maxItems": 50 },
                "preset": { "type": "string" },
                "rules": { "type": ["string", "null"], "description": "CleverScript source" },
                "display_name": { "type": ["string", "null"] }
            }
        }),
        ("taste_write", "batch_update") => json!({
            "type": "object",
            "properties": {
                "feedback": { "type": "array", "items": feedback_entry_schema() },
                "playlists": { "type": "array", "items": { "type": "object" } },
                "removePlaylists": { "type": "array", "items": { "type": "string" } },
                "profile": { "type": "object" }
            }
        }),
        ("music_add_track", _) => json!({
            "type": "object",
            "required": ["title"],
            "properties": {
                "title": { "type": "string" },
                "artist": { "type": "string" },
                "album": { "type": "string" },
                "key": { "type": "string", "description": "data/<key>/ directory; defaults to youtube_id or ocr-<ocr_id>" },
                "duration_ms": { "type": "integer" },
                "youtube_id": { "type": "string" },
                "ocr_id": { "type": "string", "description": "OCR00776; repos with catalog/id_source take this number as the permanent id" },
                "availability": { "type": "string" },
                "path": { "type": "string" },
                "origin": { "type": "string" }
            }
        }),
        _ => json!({ "type": "object" }),
    }
}

fn schema_for_via(via: &str) -> Value {
    match via {
        "git_read" => json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "path": { "type": "string", "description": "Repo-relative path" },
                "offset": { "type": "integer", "minimum": 0 },
                "limit": { "type": "integer", "minimum": 1, "maximum": 40000 }
            }
        }),
        "json_match" => json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "minLength": 2 },
                "id": { "type": "string" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
            }
        }),
        "events_lookup" => json!({
            "type": "object",
            "properties": {
                "eventId": { "type": "string" },
                "titleQuery": { "type": "string" },
                "refYear": { "type": "integer", "description": "Reference CE year (default: current UTC year)" },
                "blipAdjust": { "type": "boolean", "default": true }
            }
        }),
        "research_status" => json!({
            "type": "object",
            "required": ["question"],
            "properties": {
                "question": { "type": "string", "minLength": 2 },
                "query": { "type": "string" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 50 }
            }
        }),
        _ => json!({
            "type": "object",
            "required": ["query"],
            "properties": {
                "query": { "type": "string", "minLength": 2, "description": "Keyword string. Prefer a short stem (iran, not iran iranian). Morphological duplicates are collapsed." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 20 },
                "collection": { "type": "string" }
            }
        }),
    }
}

fn tools_list_payload(manifest: &McpManifest) -> Value {
    let mut tools = Vec::new();
    for (name, def) in &manifest.tools {
        let via = def.via.as_deref().unwrap_or("query");
        let schema = def.input_schema.clone().unwrap_or_else(|| {
            if via == "music_control" {
                mcp_music::schema_for(def.op.as_deref().unwrap_or(name))
            } else if matches!(via, "taste_read" | "taste_write" | "music_add_track") {
                schema_for_op(via, def.op.as_deref().unwrap_or(name))
            } else if matches!(via, "user_batch" | "user_read") {
                mcp_user_batch::schema_for(via, &def.user_batch.clone().unwrap_or_default())
            } else {
                schema_for_via(via)
            }
        });
        let read_only = if via == "music_song_config" { name == super::mcp_song_config::READ } else if via == "music_import" { matches!(name.as_str(), "music_import_sources" | "music_import_status") } else if via == "music_control" { mcp_music::read_only(def.op.as_deref().unwrap_or(name)) } else { !is_write_via(via) };
        let mut names = vec![name.clone()];
        names.extend(def.aliases.clone());
        for n in names {
            tools.push(json!({
                "name": n,
                "description": def.description.clone().unwrap_or_default(),
                "inputSchema": schema,
                "annotations": { "readOnlyHint": read_only }
            }));
        }
    }
    tools.sort_by(|a, b| {
        a.get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .cmp(b.get("name").and_then(|v| v.as_str()).unwrap_or(""))
    });
    json!({ "tools": tools })
}

fn json_tool_result(data: Value) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": serde_json::to_string_pretty(&data).unwrap_or_else(|_| "{}".into())
        }],
        "isError": false
    })
}

fn json_tool_error(message: impl AsRef<str>) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": message.as_ref()
        }],
        "isError": true
    })
}

fn safe_repo_rel_path(path: &str) -> anyhow::Result<&str> {
    let p = path.trim().trim_start_matches('/');
    if p.is_empty() {
        anyhow::bail!("path is required");
    }
    if p.contains('\0') || p.split('/').any(|s| s == "..") {
        anyhow::bail!("invalid path");
    }
    Ok(p)
}

fn calendar_years_elapsed(from: i64, to: i64) -> i64 {
    if from == to {
        return 0;
    }
    if from < 0 && to > 0 {
        (to - from) - 1
    } else {
        (to - from).abs()
    }
}

fn blip_overlap_years(from: i64, to: i64) -> i64 {
    let a = from.min(to);
    let b = from.max(to);
    let start = a.max(BLIP_SIGNED_START);
    let end = b.min(BLIP_SIGNED_END);
    if end <= start {
        0
    } else {
        calendar_years_elapsed(start, end)
    }
}

fn project_signed_year(event: &Value) -> Option<i64> {
    if let Some(n) = event.get("start").and_then(|v| v.as_i64()) {
        return Some(n);
    }
    if let Some(n) = event.get("start").and_then(|v| v.as_f64()) {
        return Some(n as i64);
    }
    let dates = event.get("dates")?.as_array()?;
    for d in dates {
        if let Some(n) = d.get("start").and_then(|v| v.as_i64()) {
            return Some(n);
        }
        if let Some(n) = d.get("start").and_then(|v| v.as_f64()) {
            return Some(n as i64);
        }
    }
    None
}

fn current_utc_year() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Approximate Gregorian year from unix days (good enough for MCP elapsed estimates).
    1970 + (secs / 31_557_600) as i64
}

fn load_json_entries(
    repo_full: &std::path::PathBuf,
    branch: &str,
    source: &str,
) -> anyhow::Result<Vec<Value>> {
    let bytes = read_file_from_repo(repo_full, branch, source)?;
    let root: Value =
        serde_json::from_slice(&bytes).map_err(|e| anyhow::anyhow!("{source}: {e}"))?;
    Ok(match root {
        Value::Array(a) => a,
        Value::Object(o) => {
            if let Some(Value::Array(a)) = o
                .get("claims")
                .or_else(|| o.get("entries"))
                .or_else(|| o.get("events"))
            {
                // Flatten nested timeline trees when present.
                let mut out = Vec::new();
                fn walk(nodes: &[Value], out: &mut Vec<Value>) {
                    for n in nodes {
                        if let Value::Object(obj) = n {
                            out.push(Value::Object(obj.clone()));
                            if let Some(Value::Array(ch)) = obj.get("children") {
                                walk(ch, out);
                            }
                        }
                    }
                }
                walk(a, &mut out);
                if out.is_empty() {
                    a.clone()
                } else {
                    out
                }
            } else {
                o.values().cloned().collect()
            }
        }
        other => vec![other],
    })
}

fn call_tool(
    state: &AppState,
    repo_name: &str,
    branch: &str,
    manifest: &McpManifest,
    tool_name: &str,
    arguments: &Value,
    caller: &McpCaller,
) -> Value {
    let repo_full = state.repo_path.join(format!("{}.git", repo_name));
    let Some((canonical, def)) = resolve_tool(manifest, tool_name) else {
        return json_tool_error(format!("unknown tool: {tool_name}"));
    };
    let via = def.via.as_deref().unwrap_or("query");

    if via == "music_song_config" {
        use super::mcp_song_config as song;
        if repo_name != song::REPO || branch != song::BRANCH || !matches!(canonical, song::READ | song::UPDATE) {
            return json_tool_error("Song configuration is unavailable for this repository");
        }
        return super::run_off_accept(|| match song::call(state, canonical, arguments, caller) {
            Ok(data) => json_tool_result(data),
            Err(error) if error.downcast_ref::<super::write::RefAdvanced>().is_some()
                || error.to_string() == "song_revision_conflict" => json!({
                    "isError":true, "structuredContent":{"error":"song_revision_conflict"},
                    "content":[{"type":"text","text":"This song changed. Reload it before publishing."}]
                }),
            Err(error) if error.to_string() == "authorization_required" => json!({
                "isError":true, "structuredContent":{"error":"authorization_required"},
                "content":[{"type":"text","text":"Song publishing requires scoped passkey approval."}]
            }),
            Err(error) => json_tool_error(error.to_string()),
        });
    }

    if repo_name == "clevos-si-staging" {
        let fixture = json!({"checks": [{"id": "assistant-mcp-smoke", "result": "verified"}]});
        if std::env::var("RELAY_MUSIC_STAGING").as_deref() != Ok("1")
            || branch != "assistant-smoke" || canonical != "record_assistant_smoke"
            || via != "user_batch" || *arguments != fixture
            || !caller.gateway_grant.as_ref().is_some_and(|grant| {
                grant.allows(repo_name, branch, canonical, via, canonical)
            })
        {
            return json_tool_error("a scoped assistant staging grant and the approved fixture are required");
        }
    }

    if via == "music_import" {
        if !caller.gateway_grant.as_ref().is_some_and(|grant| grant.allows(repo_name, branch, canonical, via, canonical))
            || caller.require_role(repo_name, crate::access::RepoRole::Write).is_err()
        {
            return json!({
                "isError": true, "structuredContent": {"error":"authorization_required"},
                "content":[{"type":"text","text":"Music import approval is required."}]
            });
        }
        return super::run_off_accept(|| match super::mcp_music_import::call(state, canonical, arguments, caller) {
            Ok(data) => json_tool_result(data),
            Err(_) if canonical == "music_import_batch" || canonical == "music_import_status" => json!({
                "isError":true, "structuredContent":{"error":"temporarily_unavailable"},
                "content":[{"type":"text","text":"Music import temporarily unavailable."}]
            }),
            Err(_) => json_tool_error("Music import could not be prepared. Check the source and track details."),
        });
    }

    if repo_name == "clevos-music-taste" && std::env::var("RELAY_MUSIC_STAGING").as_deref() == Ok("1")
        && via == "taste_write" && !caller.gateway_grant.as_ref().is_some_and(|grant| grant.allows(
            repo_name, branch, canonical, via, def.op.as_deref().unwrap_or(canonical),
        ))
    {
        return json_tool_error("Staging playlist approval is required.".to_string());
    }

    if let Some(grant) = &caller.gateway_grant {
        let op = def.op.as_deref().unwrap_or(canonical);
        if !grant.allows(repo_name, branch, canonical, via, op) {
            return json_tool_error("insufficient scope for this Relay tool".to_string());
        }
    }

    if via == "music_control" {
        let op = def.op.as_deref().unwrap_or(canonical);
        return match mcp_music::call(repo_name, op, arguments, caller) {
            Ok(data) => json_tool_result(data),
            Err(ToolFailure::Other(e)) => json_tool_error(e.to_string()),
            Err(ToolFailure::RateLimited { .. }) => json_tool_error("rate limited".to_string()),
        };
    }

    if matches!(via, "taste_read" | "taste_write" | "music_add_track" | "user_batch" | "user_read") {
        let op = def.op.as_deref().unwrap_or(canonical);
        let ub_cfg = def.user_batch.clone().unwrap_or_default();
        let outcome = match via {
            "taste_read" => mcp_taste::taste_read(state, repo_name, branch, op, arguments, caller),
            "taste_write" => mcp_taste::taste_write(state, repo_name, branch, op, arguments, caller),
            "user_batch" => mcp_user_batch::user_batch(state, repo_name, branch, canonical, &ub_cfg, arguments, caller),
            "user_read" => mcp_user_batch::user_read(state, repo_name, branch, &ub_cfg, arguments, caller),
            _ => mcp_taste::music_add_track(state, repo_name, branch, arguments, caller),
        };
        return match outcome {
            Ok(data) => json_tool_result(data),
            Err(ToolFailure::RateLimited { retry_after_secs }) => json!({
                "content": [{
                    "type": "text",
                    "text": format!(
                        "rate limited: one commit per user per interval; retry in {retry_after_secs}s"
                    )
                }],
                "isError": true,
                "structuredContent": { "error": "rate_limited", "retry_after_secs": retry_after_secs }
            }),
            Err(ToolFailure::Other(e)) if e.downcast_ref::<super::write::RefAdvanced>().is_some() => json!({
                "isError": true,
                "structuredContent": { "error": "playlist_revision_conflict" },
                "content": [{ "type": "text", "text": "This playlist changed. Reload it before saving or deleting." }]
            }),
            Err(ToolFailure::Other(e)) => json_tool_error(e.to_string()),
        };
    }

    let result = (|| -> anyhow::Result<Value> {
        match via {
            "query" => {
                let collection = arguments
                    .get("collection")
                    .and_then(|v| v.as_str())
                    .or(def.collection.as_deref())
                    .unwrap_or("index");
                let q = coerce_mcp_keyword_query(
                    arguments.get("query").or_else(|| arguments.get("q")),
                )?;
                let limit = mcp_search_limit(arguments);
                let mut outcome = execute_search_outcome(
                    &state.repo_path,
                    repo_name,
                    branch,
                    Some(q),
                    collection,
                    Some(limit),
                )?;
                outcome.results = slim_mcp_search_results(outcome.results);
                Ok(outcome.to_json_envelope())
            }
            "git_read" => {
                let raw = arguments
                    .get("path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("path is required"))?;
                let path = safe_repo_rel_path(raw)?;
                let bytes = read_file_from_repo(&repo_full, branch, path)
                    .map_err(|_| anyhow::anyhow!("file not found: {path}"))?;
                let text = String::from_utf8_lossy(&bytes);
                let offset = arguments
                    .get("offset")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as usize;
                let limit = arguments
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(12_000)
                    .clamp(1, 40_000) as usize;
                let slice: String = text.chars().skip(offset).take(limit).collect();
                Ok(json!({
                    "path": path,
                    "offset": offset,
                    "content": slice,
                    "truncated": text.chars().count() > offset + slice.chars().count(),
                }))
            }
            "json_match" => {
                let source = def
                    .source
                    .as_deref()
                    .or_else(|| arguments.get("source").and_then(|v| v.as_str()))
                    .unwrap_or("site-claims.json");
                let source = safe_repo_rel_path(source)?;
                let entries = load_json_entries(&repo_full, branch, source)?;
                let q = arguments
                    .get("query")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_lowercase();
                let id = arguments.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let limit = arguments
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|n| n.clamp(1, 100) as usize)
                    .unwrap_or(10);
                if id.is_empty() && q.len() < 2 {
                    anyhow::bail!("Provide query (min 2 chars) or id");
                }
                let mut hits = Vec::new();
                for entry in entries {
                    if !id.is_empty() {
                        let eid = entry.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        if eid == id {
                            hits.push(entry);
                            break;
                        }
                        continue;
                    }
                    let hay = serde_json::to_string(&entry)
                        .unwrap_or_default()
                        .to_lowercase();
                    let terms = keyword_and_stems(&q);
                    if terms.is_empty() {
                        continue;
                    }
                    if terms.iter().all(|t| hay.contains(t)) {
                        hits.push(entry);
                        if hits.len() >= limit {
                            break;
                        }
                    }
                }
                let empty = hits.is_empty() && id.is_empty();
                Ok(json!({
                    "source": source,
                    "query": if id.is_empty() { Value::String(q) } else { Value::Null },
                    "id": if id.is_empty() { Value::Null } else { Value::String(id.into()) },
                    "count": hits.len(),
                    "claims": hits,
                    "hint": if empty {
                        json!("No thesis card matched. Call search_site with a short stem (one word, e.g. iran) then read_article.")
                    } else {
                        Value::Null
                    },
                }))
            }
            "events_lookup" => {
                let source = def.source.as_deref().unwrap_or("data/events.json");
                let source = safe_repo_rel_path(source)?;
                let entries = load_json_entries(&repo_full, branch, source)?;
                let event_id = arguments
                    .get("eventId")
                    .or_else(|| arguments.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let title_q = arguments
                    .get("titleQuery")
                    .or_else(|| arguments.get("query"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_lowercase();
                let ref_year = arguments
                    .get("refYear")
                    .and_then(|v| v.as_i64())
                    .unwrap_or_else(current_utc_year);
                let blip_adjust = arguments
                    .get("blipAdjust")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);

                let mut found: Option<Value> = None;
                if !event_id.is_empty() {
                    found = entries
                        .into_iter()
                        .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(event_id));
                } else if title_q.len() >= 2 {
                    let terms = keyword_and_stems(&title_q);
                    if terms.is_empty() {
                        anyhow::bail!("titleQuery had no usable keywords");
                    }
                    found = entries.into_iter().find(|e| {
                        let title = e
                            .get("title")
                            .or_else(|| e.get("name"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_lowercase();
                        let hay = format!(
                            "{} {}",
                            title,
                            serde_json::to_string(e).unwrap_or_default().to_lowercase()
                        );
                        terms.iter().all(|t| hay.contains(t))
                    });
                } else {
                    anyhow::bail!("Provide eventId or titleQuery (min 2 chars)");
                }

                let Some(event) = found else {
                    anyhow::bail!("event not found");
                };
                let signed = project_signed_year(&event);
                let mut elapsed = Map::new();
                if let Some(y) = signed {
                    let cal = calendar_years_elapsed(y, ref_year);
                    elapsed.insert("calendarYears".into(), json!(cal));
                    if blip_adjust {
                        let overlap = blip_overlap_years(y, ref_year);
                        elapsed.insert(
                            "blipAdjustedYears".into(),
                            json!(cal.saturating_sub(overlap)),
                        );
                        elapsed.insert(
                            "note".into(),
                            json!(format!(
                                "blip interval {BLIP_SIGNED_START}..{BLIP_SIGNED_END} omitted when overlapping"
                            )),
                        );
                    }
                    elapsed.insert("refYear".into(), json!(ref_year));
                    elapsed.insert("signedYear".into(), json!(y));
                }

                Ok(json!({
                    "event": event,
                    "projectSignedYear": signed,
                    "elapsed": elapsed,
                    "coverage": if signed.is_some() { "ok" } else { "no_signed_year" },
                }))
            }
            "research_status" => {
                let question = arguments
                    .get("question")
                    .or_else(|| arguments.get("query"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if question.len() < 2 {
                    anyhow::bail!("question must be at least 2 characters");
                }
                let collection = def.collection.as_deref().unwrap_or("index");
                let limit = arguments
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|n| n.clamp(1, 50) as usize)
                    .unwrap_or(8);
                let hits = slim_mcp_search_results(execute_search_limited(
                    &state.repo_path,
                    repo_name,
                    branch,
                    Some(Value::String(question.clone())),
                    collection,
                    Some(limit),
                )?);
                let coverage = if hits.is_empty() {
                    "not_in_corpus"
                } else {
                    "partial"
                };
                Ok(json!({
                    "coverage": coverage,
                    "confidence": if hits.is_empty() { "low" } else { "medium" },
                    "searched": { "queries": [question], "toolsCalled": ["research_status", "search"] },
                    "corpusHits": hits,
                    "gaps": if hits.is_empty() {
                        json!(["No sqlite/QUERY hits. Try a short stem (one word) rather than overlapping forms like iran iranian."])
                    } else {
                        json!([])
                    },
                    "suggestedNextSteps": if hits.is_empty() {
                        json!([{ "action": "broaden_query", "detail": "Try one stem (iran, hormuz) then read_article on a hit path" }])
                    } else {
                        json!([{ "action": "read_article", "detail": "Call fetch/read_article on top hit paths" }])
                    },
                }))
            }
            other => anyhow::bail!("unsupported tool via: {other}"),
        }
    })();

    match result {
        Ok(data) => json_tool_result(data),
        Err(e) => json_tool_error(e.to_string()),
    }
}

fn handle_jsonrpc(
    state: &AppState,
    repo_name: &str,
    branch: &str,
    manifest: &McpManifest,
    body: &Value,
    caller: &McpCaller,
) -> Value {
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let method = body.get("method").and_then(|m| m.as_str()).unwrap_or("");

    // Notifications: no JSON-RPC response body required.
    if body.get("id").is_none() && (method.starts_with("notifications/") || method == "initialized")
    {
        return json!({});
    }

    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {
                "tools": { "listChanged": false }
            },
            "serverInfo": {
                "name": manifest.name.clone().unwrap_or_else(|| format!("relay-{repo_name}")),
                "version": manifest.version.clone().unwrap_or_else(|| "0.1.0".into())
            }
        })),
        "tools/list" | "list_tools" => Ok(tools_list_payload(manifest)),
        "tools/call" | "call_tool" => {
            let params = body.get("params").cloned().unwrap_or(json!({}));
            let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
            if name.is_empty() {
                Err(anyhow::anyhow!("params.name is required"))
            } else {
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                // tools/call errors are returned as tool results with isError (MCP convention),
                // not as JSON-RPC errors, when the method itself is valid.
                Ok(call_tool(state, repo_name, branch, manifest, name, &args, caller))
            }
        }
        "ping" => Ok(json!({})),
        "" => Err(anyhow::anyhow!("missing method")),
        other => Err(anyhow::anyhow!("Method not found: {other}")),
    };

    match result {
        Ok(r) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": r
        }),
        Err(e) => {
            let code = if e.to_string().starts_with("Method not found") {
                -32601
            } else if e.to_string().contains("required") {
                -32602
            } else {
                -32000
            };
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": code, "message": e.to_string() }
            })
        }
    }
}

fn mcp_enabled(state: &AppState, repo_name: &str, branch: &str) -> bool {
    let Some(repo) = open_repo(&state.repo_path, repo_name) else {
        return false;
    };
    let Some((oid, _, _)) = get_branch_commit_info(&repo, branch) else {
        return false;
    };
    let repo_full = state.repo_path.join(format!("{}.git", repo_name));
    let cfg = read_relay_config(&repo, &oid).unwrap_or_default();
    index_policy::clever_mcp_hook_path(&cfg).is_some()
        || read_file_from_repo(&repo_full, branch, "mcp.yaml").is_ok()
}

/// `Some(secs)` when a (non-batch) tool result says the taste commit limit was hit.
fn rate_limit_retry_after(resp: &Value) -> Option<u64> {
    let sc = resp.pointer("/result/structuredContent")?;
    if sc.get("error").and_then(|v| v.as_str()) != Some("rate_limited") {
        return None;
    }
    sc.get("retry_after_secs").and_then(|v| v.as_u64())
}

fn json_response(status: StatusCode, body: Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        Json(body),
    )
        .into_response()
}

/// GET /api/mcp/:repo — health when `?health=1`.
pub async fn get_mcp(
    State(state): State<AppState>,
    method: axum::http::Method,
    headers: HeaderMap,
    AxPath(repo): AxPath<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Some(resp) = super::node_api::if_not_node_ops(
        state.clone(),
        method,
        headers,
        format!("api/mcp/{repo}"),
        Some(Query(q.clone())),
        axum::body::Bytes::new(),
    )
    .await
    {
        return resp;
    }
    if q.get("health").map(|s| s.as_str()) != Some("1") {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "POST, GET, DELETE")],
            "Use POST for MCP JSON-RPC, GET ?health=1, or DELETE for session teardown",
        )
            .into_response();
    }
    let repo_full = state.repo_path.join(format!("{}.git", repo));
    if !repo_full.exists() {
        return json_response(StatusCode::NOT_FOUND, json!({ "error": "repo not found" }));
    }
    let branch = DEFAULT_BRANCH;
    let enabled = mcp_enabled(&state, &repo, branch);
    let (name, version, tool_count) = if enabled {
        let manifest = load_manifest(&repo_full, branch);
        (
            manifest.name.unwrap_or_else(|| format!("relay-{repo}")),
            manifest.version.unwrap_or_else(|| "0.1.0".into()),
            manifest.tools.len(),
        )
    } else {
        (format!("relay-{repo}"), "0.1.0".into(), 0)
    };
    json_response(
        StatusCode::OK,
        json!({
            "name": name,
            "version": version,
            "status": if enabled { "ok" } else { "disabled" },
            "transport": "streamable-http",
            "stateless": true,
            "mcpEnabled": enabled,
            "toolCount": tool_count,
        }),
    )
}

/// DELETE /api/mcp/:repo — stateless session teardown (noop).
pub async fn delete_mcp(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxPath(repo): AxPath<String>,
) -> Response {
    if !crate::helpers::host_is_node_ops_api(state.node_fqdn.as_deref(), &headers) {
        return super::node_api::dispatch_site(
            state,
            axum::http::Method::DELETE,
            headers,
            format!("api/mcp/{repo}"),
            None,
            axum::body::Bytes::new(),
        )
        .await;
    }
    let repo_full = state.repo_path.join(format!("{}.git", repo));
    if !repo_full.exists() {
        return json_response(StatusCode::NOT_FOUND, json!({ "error": "repo not found" }));
    }
    StatusCode::NO_CONTENT.into_response()
}

/// POST /api/mcp/:repo — MCP JSON-RPC (stateless). The router uses this form so a device's `Relay-Sig`
/// can cover the exact body bytes; it identifies the caller, then runs the same handler as [`post_mcp`].
pub async fn post_mcp_raw(
    State(state): State<AppState>,
    AxPath(repo): AxPath<String>,
    headers: axum::http::HeaderMap,
    raw: axum::body::Bytes,
) -> Response {
    let caller = McpCaller::from_request(&headers, "POST", &format!("/api/mcp/{repo}"), &raw);
    let body = if raw.is_empty() { None } else { serde_json::from_slice::<Value>(&raw).ok().map(Json) };
    post_mcp_as(state, repo, headers, body, caller).await
}

/// POST /api/mcp/:repo — MCP JSON-RPC (stateless), legacy token callers only.
pub async fn post_mcp(
    State(state): State<AppState>,
    AxPath(repo): AxPath<String>,
    headers: axum::http::HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    let caller = McpCaller::from_headers(&headers);
    post_mcp_as(state, repo, headers, body, caller).await
}

async fn post_mcp_as(
    state: AppState,
    repo: String,
    headers: axum::http::HeaderMap,
    body: Option<Json<Value>>,
    mut caller: McpCaller,
) -> Response {
    if !crate::helpers::host_is_node_ops_api(state.node_fqdn.as_deref(), &headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let repo_full = state.repo_path.join(format!("{}.git", repo));
    if !repo_full.exists() {
        return json_response(StatusCode::NOT_FOUND, json!({ "error": "repo not found" }));
    }

    let branch = headers
        .get(crate::HEADER_BRANCH)
        .and_then(|v| v.to_str().ok())
        .unwrap_or(DEFAULT_BRANCH);

    if !mcp_enabled(&state, &repo, branch) {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({
                "error": "MCP not enabled for this repo. Add mcp.yaml and/or server.hooks.mcp in .relay.yaml"
            }),
        );
    }

    let Some(Json(body)) = body else {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "JSON body required" }),
        );
    };

    let mut manifest = load_manifest(&repo_full, branch);
    if super::mcp_music_import::enabled(&repo, branch) {
        for (tool, required) in [
            ("music_import_sources", json!([])),
            ("music_import_prepare", json!(["source_id","import_id","metadata","audio"])),
            ("music_import_batch", json!(["source_id","items"])),
            ("music_import_status", json!(["source_id","import_ids"])),
        ] {
            manifest.tools.insert(tool.into(), McpToolDef {
                via: Some("music_import".into()),
                input_schema: Some(json!({"type":"object","required":required,"properties":{
                    "source_id":{"const":"clevos-music"},
                    "import_id":{"type":"string","format":"uuid"},
                    "metadata":{"type":"object","required":["title","artist","album"]},
                    "audio":{"type":"object","required":["content_type","size","sha256","duration_ms"]},
                    "items":{"type":"array","minItems":1,"maxItems":10},
                    "import_ids":{"type":"array","minItems":1,"maxItems":10}
                }})),
                ..Default::default()
            });
        }
    }
    caller.attach_gateway_grant(&repo).await;

    if let Value::Array(batch) = &body {
        let out: Vec<Value> = batch
            .iter()
            .map(|b| handle_jsonrpc(&state, &repo, branch, &manifest, b, &caller))
            .filter(|r| r.as_object().map(|o| !o.is_empty()).unwrap_or(true))
            .collect();
        return json_response(StatusCode::OK, Value::Array(out));
    }

    let resp = handle_jsonrpc(&state, &repo, branch, &manifest, &body, &caller);
    if resp.as_object().map(|o| o.is_empty()).unwrap_or(false) {
        return StatusCode::ACCEPTED.into_response();
    }
    if let Some(retry_after) = rate_limit_retry_after(&resp) {
        let mut out = json_response(StatusCode::TOO_MANY_REQUESTS, resp);
        if let Ok(v) = header::HeaderValue::from_str(&retry_after.to_string()) {
            out.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return out;
    }
    json_response(StatusCode::OK, resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_alias() {
        let mut tools = HashMap::new();
        tools.insert(
            "search_site".into(),
            McpToolDef {
                aliases: vec!["search".into()],
                via: Some("query".into()),
                ..Default::default()
            },
        );
        let m = McpManifest {
            tools,
            ..Default::default()
        };
        assert!(resolve_tool(&m, "search").is_some());
        assert!(resolve_tool(&m, "search_site").is_some());
        assert!(resolve_tool(&m, "nope").is_none());
    }

    #[test]
    fn rejects_path_traversal() {
        assert!(safe_repo_rel_path("../etc/passwd").is_err());
        assert!(safe_repo_rel_path("ok/file.md").is_ok());
    }

    #[test]
    fn blip_elapsed_math() {
        // From -670 to 1053 is the full phantom span.
        let full = calendar_years_elapsed(BLIP_SIGNED_START, BLIP_SIGNED_END);
        assert!(full > 1700);
        let overlap = blip_overlap_years(-1000, 2000);
        assert_eq!(overlap, full);
        let none = blip_overlap_years(1200, 1800);
        assert_eq!(none, 0);
    }

    #[test]
    fn rate_limited_tool_result_maps_to_retry_after() {
        let resp = json!({
            "jsonrpc": "2.0", "id": 1,
            "result": { "isError": true, "structuredContent": { "error": "rate_limited", "retry_after_secs": 1234 } }
        });
        assert_eq!(rate_limit_retry_after(&resp), Some(1234));
        let ok = json!({ "result": { "isError": false } });
        assert_eq!(rate_limit_retry_after(&ok), None);
        let other = json!({ "result": { "structuredContent": { "error": "nope" } } });
        assert_eq!(rate_limit_retry_after(&other), None);
    }

    #[test]
    fn write_tools_are_not_marked_read_only() {
        let manifest: McpManifest = serde_yaml::from_str(
            "tools:\n  set_feedback:\n    via: taste_write\n    op: set_feedback\n  list_taste:\n    via: taste_read\n    op: list_taste\n  add_track:\n    via: music_add_track\n",
        )
        .unwrap();
        let list = tools_list_payload(&manifest);
        let tools = list["tools"].as_array().unwrap();
        let hint = |name: &str| {
            tools
                .iter()
                .find(|t| t["name"] == name)
                .map(|t| t["annotations"]["readOnlyHint"].clone())
        };
        assert_eq!(hint("set_feedback"), Some(json!(false)));
        assert_eq!(hint("add_track"), Some(json!(false)));
        assert_eq!(hint("list_taste"), Some(json!(true)));
        let set = tools.iter().find(|t| t["name"] == "set_feedback").unwrap();
        assert_eq!(set["inputSchema"]["required"][0], "ref");
    }

    #[test]
    fn user_batch_tools_list_and_read_only_hints() {
        let manifest: McpManifest = serde_yaml::from_str(
            "tools:\n  batch_stats:\n    via: user_batch\n    userBatch:\n      user: uuid\n      collections:\n        days:\n          path: \"users/{user}/days/{id}.json\"\n          id: day\n  get_user:\n    via: user_read\n    userBatch:\n      files:\n        profile: \"users/{user}/profile.json\"\n",
        )
        .unwrap();
        let list = tools_list_payload(&manifest);
        let tools = list["tools"].as_array().unwrap();
        let get = |n: &str| tools.iter().find(|t| t["name"] == n).unwrap().clone();
        assert_eq!(get("batch_stats")["annotations"]["readOnlyHint"], false);
        assert_eq!(get("get_user")["annotations"]["readOnlyHint"], true);
        assert_eq!(get("batch_stats")["inputSchema"]["properties"]["days"]["type"], "array");
    }
}
