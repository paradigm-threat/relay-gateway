//! SI routine / inference cache (Phase 10 / M5).
//!
//! Distro seed catalog + durable local store + LAN peer HTTP. MCP tools
//! (`si_classify`, `si_cache_lookup`, …) remain the sole agent/user contract on
//! `POST /api/mcp/clevos-os`. Peer plumbing is `GET|PUT /api/si-cache/*`.
//! Product language: SI (not "AI").
//!
//! Enable fleet arm via `RELAY_INFERENCE_CACHE=1` or alias `RELAY_SI_CACHE=1`.
//! Peer bases: `RELAY_SI_CACHE_PEERS` (comma/semicolon HTTP bases).
//! Persist path: `RELAY_SI_CACHE_PATH` or `$RELAY_INSTALL_ROOT/state/si-routine-cache.json`
//! or `~/.local/state/clevos/si-routine-cache.json`.
//! Distro seed (M5): `RELAY_SI_SEED_PATH` or `$RELAY_INSTALL_ROOT/si-cache/si_routine_seed.json`
//! (appliance `/opt/clevos/si-cache/…`); else embedded `si_routine_seed.json`.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tracing::{info, warn};

const SEED_JSON: &str = include_str!("si_routine_seed.json");
const SCHEMA_VERSION: &str = "1";
const LAN_TIMEOUT_MS: u64 = 1500;

fn env_truthy(key: &str) -> bool {
    matches!(
        std::env::var(key)
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// True when LAN SI routine / inference cache is requested.
pub fn enabled() -> bool {
    env_truthy("RELAY_INFERENCE_CACHE") || env_truthy("RELAY_SI_CACHE")
}

/// Seed always available; env arms fleet-facing intent + LAN path.
pub fn spawn() -> bool {
    let _ = store();
    let armed = enabled();
    let peers = peer_bases().len();
    let persist = persist_path();
    if armed {
        info!(
            seed = store().seed_count(),
            seed_origin = store().seed_origin(),
            peers,
            persist = %persist.display(),
            "inference_cache: SI routine store ready (fleet arm; LAN peers + persist)"
        );
    } else {
        info!(
            seed = store().seed_count(),
            seed_origin = store().seed_origin(),
            persist = %persist.display(),
            "inference_cache: SI routine store ready (local; set RELAY_INFERENCE_CACHE=1 for fleet arm)"
        );
    }
    true
}

pub fn cache_armed() -> bool {
    enabled() || store().seed_count() > 0
}

pub fn store() -> &'static SiRoutineStore {
    static STORE: OnceLock<SiRoutineStore> = OnceLock::new();
    STORE.get_or_init(SiRoutineStore::load)
}

/// HTTP bases for LAN SI cache peers (`RELAY_SI_CACHE_PEERS`).
pub fn peer_bases() -> Vec<String> {
    let raw = std::env::var("RELAY_SI_CACHE_PEERS").unwrap_or_default();
    raw.split([',', ';'])
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty() && (s.starts_with("http://") || s.starts_with("https://")))
        .collect()
}

pub fn persist_path() -> PathBuf {
    if let Ok(p) = std::env::var("RELAY_SI_CACHE_PATH") {
        let t = p.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    if let Ok(root) = std::env::var("RELAY_INSTALL_ROOT") {
        let t = root.trim();
        if !t.is_empty() {
            return PathBuf::from(t).join("state/si-routine-cache.json");
        }
    }
    let state = std::env::var("XDG_STATE_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".local/state"))
        })
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    state.join("clevos/si-routine-cache.json")
}

/// Resolve the curated distro seed JSON (M5). Prefer explicit env, then install-root /
/// appliance tip paths; `None` means use the compile-time embed.
pub fn seed_file_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("RELAY_SI_SEED_PATH") {
        let t = p.trim();
        if !t.is_empty() {
            let pb = PathBuf::from(t);
            if pb.is_file() {
                return Some(pb);
            }
        }
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(root) = std::env::var("RELAY_INSTALL_ROOT") {
        let t = root.trim();
        if !t.is_empty() {
            let root = PathBuf::from(t);
            candidates.push(root.join("si-cache/si_routine_seed.json"));
            candidates.push(root.join("web/si-cache/si_routine_seed.json"));
        }
    }
    candidates.push(PathBuf::from("/opt/clevos/si-cache/si_routine_seed.json"));
    candidates.push(PathBuf::from("/opt/clevos/web/si-cache/si_routine_seed.json"));
    for c in candidates {
        if c.is_file() {
            return Some(c);
        }
    }
    None
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ToolPlanStep {
    pub tool: String,
    #[serde(default)]
    pub args: Map<String, Value>,
    #[serde(default)]
    pub confirm_required: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SeedRoutine {
    pub template_id: String,
    #[serde(default)]
    pub slots_schema: Vec<String>,
    pub summary: String,
    #[serde(default)]
    pub confirm_required: bool,
    pub plan: Vec<ToolPlanStep>,
}

#[derive(Debug, Deserialize)]
struct SeedFile {
    #[serde(default)]
    schema_version: String,
    /// Expected `distro` for public catalog; ignored if empty.
    #[serde(default)]
    privacy: String,
    #[serde(default)]
    curated: bool,
    routines: Vec<SeedRoutine>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheEntry {
    #[serde(default)]
    slots_schema: Vec<String>,
    plan: Vec<ToolPlanStep>,
    summary: String,
    #[serde(default)]
    confirm_required: bool,
    #[serde(default = "default_privacy")]
    privacy: String,
    /// `local` | `lan` | `distro`
    source: String,
}

fn default_privacy() -> String {
    "local".into()
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistFile {
    schema_version: String,
    entries: HashMap<String, CacheEntry>,
}

#[derive(Debug, Default)]
struct Stats {
    hits: u64,
    misses: u64,
    puts: u64,
    lan_hits: u64,
    last_status: Option<String>,
}

pub struct SiRoutineStore {
    entries: Mutex<HashMap<String, CacheEntry>>,
    stats: Mutex<Stats>,
    schema_version: String,
    seed_count: usize,
    persist_path: PathBuf,
    /// Where the distro seed was loaded from (`embedded` or a filesystem path).
    seed_origin: String,
}

impl SiRoutineStore {
    fn load() -> Self {
        Self::load_at(persist_path())
    }

    fn load_at(persist_path: PathBuf) -> Self {
        let (seed, seed_origin) = load_seed_file();
        let mut entries = HashMap::new();
        for r in &seed.routines {
            let summary = redact_for_distro(&r.summary);
            let plan = redact_plan_for_distro(&r.plan);
            entries.insert(
                r.template_id.clone(),
                CacheEntry {
                    slots_schema: r.slots_schema.clone(),
                    plan,
                    summary,
                    confirm_required: r.confirm_required,
                    privacy: "distro".into(),
                    source: "distro".into(),
                },
            );
        }
        let seed_count = entries.len();
        let schema_version = if seed.schema_version.is_empty() {
            SCHEMA_VERSION.into()
        } else {
            seed.schema_version
        };
        let _ = seed.privacy;
        let _ = seed.curated;
        if let Some(disk) = read_persist(&persist_path) {
            for (k, v) in disk.entries {
                // Never let disk overwrite distro seed with a weaker source unless
                // the disk entry is an intentional local/lan put for a new id —
                // same id: local/lan overlay wins (operator put).
                if v.source == "distro" {
                    continue;
                }
                entries.insert(k, v);
            }
        }
        Self {
            entries: Mutex::new(entries),
            stats: Mutex::new(Stats::default()),
            schema_version,
            seed_count,
            persist_path,
            seed_origin,
        }
    }

    pub fn seed_count(&self) -> usize {
        self.seed_count
    }

    pub fn seed_origin(&self) -> &str {
        &self.seed_origin
    }

    pub fn schema_version(&self) -> &str {
        &self.schema_version
    }

    pub fn persist_path_display(&self) -> String {
        self.persist_path.display().to_string()
    }

    pub fn classify(&self, ask: &str) -> Value {
        match classify_ask(ask) {
            Some((template_id, slots, confidence)) => json!({
                "template_id": template_id,
                "slots": slots,
                "confidence": confidence,
                "schema_version": self.schema_version,
            }),
            None => json!({ "kind": "non_os", "ask": ask }),
        }
    }

    /// MCP lookup: tip-local → LAN peers → miss (backends deferred).
    pub fn lookup(&self, template_id: &str, slots: &Value, schema_version: Option<&str>) -> Value {
        if let Some(sv) = schema_version {
            if !sv.is_empty() && sv != self.schema_version {
                self.record_miss();
                return json!({
                    "status": "MISS",
                    "reason": "schema_version_mismatch",
                    "expected": self.schema_version,
                    "got": sv,
                });
            }
        }

        if let Some(hit) = self.lookup_local(template_id, slots) {
            self.record_hit(false);
            return sanitize_hit(hit);
        }

        // LAN only when fleet arm is on (or peers explicitly configured).
        if enabled() || !peer_bases().is_empty() {
            if let Some(mut hit) = lan_lookup(template_id, slots, &self.schema_version) {
                // Cache LAN hit tip-locally for next ask; keep source as lan.
                if let Some(entry) = entry_from_hit(&hit) {
                    self.insert_memory(template_id, entry);
                    let _ = self.persist_durable();
                }
                if let Some(obj) = hit.as_object_mut() {
                    obj.insert("source".into(), json!("lan"));
                }
                self.record_hit(true);
                return sanitize_hit(hit);
            }
        }

        self.record_miss();
        json!({
            "status": "MISS",
            "template_id": template_id,
            "backend": "deferred",
            "message": "No local/LAN HIT; built-in backends deferred (OS seed + LAN store are live)",
        })
    }

    /// Local-only lookup (no LAN hop). Used by peer HTTP and unit tests.
    pub fn lookup_local(&self, template_id: &str, slots: &Value) -> Option<Value> {
        let entries = self.entries.lock().expect("si cache lock");
        let entry = entries.get(template_id)?;
        let slot_map = slots_as_map(slots);
        let plan = render_plan(&entry.plan, &slot_map);
        let summary = render_summary(&entry.summary, &slot_map);
        Some(json!({
            "status": "HIT",
            "source": entry.source,
            "template_id": template_id,
            "schema_version": self.schema_version,
            "confirm_required": entry.confirm_required,
            "privacy": entry.privacy,
            "slots_schema": entry.slots_schema,
            "plan": {
                "summary": summary,
                "steps": plan,
            },
            // Raw template bits for peer put/replay
            "raw_summary": entry.summary,
            "raw_plan": entry.plan,
        }))
    }

    /// Raw entry export for peer PUT (template placeholders intact).
    pub fn export_entry(&self, template_id: &str) -> Option<Value> {
        let entries = self.entries.lock().expect("si cache lock");
        let entry = entries.get(template_id)?;
        Some(json!({
            "template_id": template_id,
            "slots_schema": entry.slots_schema,
            "summary": entry.summary,
            "confirm_required": entry.confirm_required,
            "privacy": entry.privacy,
            "source": entry.source,
            "schema_version": self.schema_version,
            "plan": { "steps": entry.plan },
        }))
    }

    pub fn put_with_confirm(
        &self,
        template_id: &str,
        slots_schema: &[String],
        plan: Value,
        summary: Option<String>,
        privacy: &str,
        confirm_required: bool,
        confirm: bool,
    ) -> Result<Value, String> {
        if privacy != "local" && !confirm {
            return Err(format!(
                "confirm: true required when privacy is '{privacy}' (not local)"
            ));
        }
        let steps = parse_plan_steps(&plan)?;
        // Public distro promotion: redact home paths / PII. LAN (fleet) may stay richer.
        let (summary, plan_steps) = if privacy == "distro" {
            (
                redact_for_distro(
                    &summary.unwrap_or_else(|| format!("Cached plan for {template_id}")),
                ),
                redact_plan_for_distro(&steps),
            )
        } else {
            (
                summary.unwrap_or_else(|| format!("Cached plan for {template_id}")),
                steps,
            )
        };
        let entry = CacheEntry {
            slots_schema: slots_schema.to_vec(),
            plan: plan_steps,
            summary,
            confirm_required,
            privacy: privacy.into(),
            source: "local".into(),
        };
        let key = template_id.to_string();
        self.insert_memory(&key, entry.clone());
        {
            let mut s = self.stats.lock().expect("si stats lock");
            s.puts += 1;
        }
        if let Err(e) = self.persist_durable() {
            warn!(error = %e, "inference_cache: persist failed after put");
        }

        let mut propagated = Vec::new();
        let mut warm = false;
        if privacy == "fleet" || privacy == "distro" {
            propagated = propagate_put(&key, &entry);
            warm = announce_warm(&key);
        }

        Ok(json!({
            "stored": true,
            "key": key,
            "privacy": privacy,
            "redacted": privacy == "distro",
            "persisted": true,
            "persist_path": self.persist_path_display(),
            "propagated_peers": propagated,
            "irc_warm": warm,
        }))
    }

    /// Accept a peer-pushed fleet entry (source becomes `lan`).
    pub fn accept_peer_entry(&self, body: &Value) -> Result<Value, String> {
        let template_id = body
            .get("template_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "template_id required".to_string())?;
        let plan = body
            .get("plan")
            .cloned()
            .ok_or_else(|| "plan required".to_string())?;
        let steps = parse_plan_steps(&plan)?;
        let slots_schema: Vec<String> = body
            .get("slots_schema")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let privacy = body
            .get("privacy")
            .and_then(|v| v.as_str())
            .unwrap_or("fleet")
            .to_string();
        if privacy == "local" {
            return Err("peer put rejected for privacy=local".into());
        }
        let entry = CacheEntry {
            slots_schema,
            plan: steps,
            summary: body
                .get("summary")
                .and_then(|v| v.as_str())
                .unwrap_or("LAN SI routine")
                .to_string(),
            confirm_required: body
                .get("confirm_required")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            privacy,
            source: "lan".into(),
        };
        self.insert_memory(template_id, entry);
        self.persist_durable()?;
        {
            let mut s = self.stats.lock().expect("si stats lock");
            s.puts += 1;
        }
        Ok(json!({
            "stored": true,
            "key": template_id,
            "source": "lan",
            "persisted": true,
        }))
    }

    /// Drop a non-seed entry (IRC invalidate).
    pub fn invalidate(&self, template_id: &str) -> Value {
        let mut entries = self.entries.lock().expect("si cache lock");
        let removed = match entries.get(template_id) {
            Some(e) if e.source != "distro" => {
                entries.remove(template_id);
                true
            }
            _ => false,
        };
        drop(entries);
        if removed {
            let _ = self.persist_durable();
        }
        json!({ "invalidated": removed, "template_id": template_id })
    }

    /// Pull a template from configured peers into local store (IRC WARM).
    pub fn warm_from_peers(&self, template_id: &str) -> Value {
        if self.lookup_local(template_id, &json!({})).is_some() {
            return json!({ "warmed": false, "reason": "already_present", "template_id": template_id });
        }
        for base in peer_bases() {
            if let Some(entry) = fetch_peer_entry(&base, template_id) {
                self.insert_memory(template_id, entry);
                let _ = self.persist_durable();
                return json!({
                    "warmed": true,
                    "template_id": template_id,
                    "from": base,
                    "source": "lan",
                });
            }
        }
        json!({ "warmed": false, "reason": "peers_miss", "template_id": template_id })
    }

    pub fn stats(&self) -> Value {
        let s = self.stats.lock().expect("si stats lock");
        let n = self.entries.lock().expect("si cache lock").len();
        json!({
            "armed": cache_armed(),
            "fleet_armed": enabled(),
            "schema_version": self.schema_version,
            "entries": n,
            "seed_count": self.seed_count,
            "seed_origin": self.seed_origin,
            "hits": s.hits,
            "misses": s.misses,
            "puts": s.puts,
            "lan_hits": s.lan_hits,
            "last_status": s.last_status,
            "persist_path": self.persist_path_display(),
            "peers": peer_bases(),
        })
    }

    fn insert_memory(&self, template_id: &str, entry: CacheEntry) {
        self.entries
            .lock()
            .expect("si cache lock")
            .insert(template_id.to_string(), entry);
    }

    fn persist_durable(&self) -> Result<(), String> {
        let entries = self.entries.lock().expect("si cache lock");
        let mut durable = HashMap::new();
        for (k, v) in entries.iter() {
            if v.source == "distro" {
                continue;
            }
            durable.insert(k.clone(), v.clone());
        }
        drop(entries);
        write_persist(&self.persist_path, &self.schema_version, durable)
    }

    fn record_hit(&self, lan: bool) {
        let mut s = self.stats.lock().expect("si stats lock");
        s.hits += 1;
        if lan {
            s.lan_hits += 1;
        }
        s.last_status = Some(if lan { "HIT_lan".into() } else { "HIT".into() });
    }

    fn record_miss(&self) {
        let mut s = self.stats.lock().expect("si stats lock");
        s.misses += 1;
        s.last_status = Some("MISS".into());
    }
}

fn load_seed_file() -> (SeedFile, String) {
    if let Some(path) = seed_file_path() {
        match std::fs::read_to_string(&path) {
            Ok(raw) => match serde_json::from_str::<SeedFile>(&raw) {
                Ok(seed) if !seed.routines.is_empty() => {
                    info!(
                        path = %path.display(),
                        count = seed.routines.len(),
                        "inference_cache: loaded distro SI seed from file"
                    );
                    return (seed, path.display().to_string());
                }
                Ok(_) => warn!(
                    path = %path.display(),
                    "inference_cache: seed file empty; using embed"
                ),
                Err(e) => warn!(
                    path = %path.display(),
                    error = %e,
                    "inference_cache: seed file parse failed; using embed"
                ),
            },
            Err(e) => warn!(
                path = %path.display(),
                error = %e,
                "inference_cache: seed file read failed; using embed"
            ),
        }
    }
    let seed: SeedFile = serde_json::from_str(SEED_JSON).expect("si_routine_seed.json");
    (seed, "embedded".into())
}

/// Redact home paths / emails / obvious PII before public distro promotion.
/// LAN (`fleet`) may keep richer content.
pub fn redact_for_distro(text: &str) -> String {
    let mut s = text.to_string();
    // Unix home: /home/alice/... → /home/<redacted>/...
    s = regex_replace_home_unix(&s);
    // macOS: /Users/alice/... → /Users/<redacted>/...
    s = regex_replace_users_macos(&s);
    // Windows: C:\Users\alice\... → C:\Users\<redacted>\...
    s = regex_replace_users_windows(&s);
    // ~/personal/... — keep ~/ but redact first private segment when it looks personal
    s = regex_replace_tilde_home(&s);
    // emails
    s = regex_replace_email(&s);
    s
}

fn redact_plan_for_distro(steps: &[ToolPlanStep]) -> Vec<ToolPlanStep> {
    steps
        .iter()
        .map(|step| {
            let mut args = Map::new();
            for (k, v) in &step.args {
                args.insert(k.clone(), redact_value_for_distro(v));
            }
            ToolPlanStep {
                tool: step.tool.clone(),
                args,
                confirm_required: step.confirm_required,
            }
        })
        .collect()
}

fn redact_value_for_distro(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(redact_for_distro(s)),
        Value::Array(a) => Value::Array(a.iter().map(redact_value_for_distro).collect()),
        Value::Object(o) => {
            let mut m = Map::new();
            for (k, vv) in o {
                m.insert(k.clone(), redact_value_for_distro(vv));
            }
            Value::Object(m)
        }
        other => other.clone(),
    }
}

fn regex_replace_home_unix(s: &str) -> String {
    // /home/<user>/... or /home/<user>
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"/home/") {
            out.push_str("/home/<redacted>");
            i += "/home/".len();
            while i < bytes.len() && bytes[i] != b'/' && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            continue;
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn regex_replace_users_macos(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"/Users/") {
            out.push_str("/Users/<redacted>");
            i += "/Users/".len();
            while i < bytes.len() && bytes[i] != b'/' && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            continue;
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn regex_replace_users_windows(s: &str) -> String {
    // Case-insensitive C:\Users\name or C:/Users/name
    let lower = s.to_ascii_lowercase();
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let lower_b = lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &lower_b[i..];
        if rest.starts_with(b"c:\\users\\") || rest.starts_with(b"c:/users/") {
            let sep = if rest.starts_with(b"c:\\users\\") {
                '\\'
            } else {
                '/'
            };
            out.push_str(&format!("C:{sep}Users{sep}<redacted>"));
            i += "c:\\users\\".len();
            while i < bytes.len() {
                let c = bytes[i] as char;
                if c == '/' || c == '\\' || c.is_whitespace() {
                    break;
                }
                i += 1;
            }
            continue;
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn regex_replace_tilde_home(s: &str) -> String {
    // ~/Documents/... stays; ~/alice-secret → ~/<redacted> only when after ~/ looks like
    // an absolute personal path with a username-like first segment AND a second segment —
    // actually docs say redact home paths. Pattern: ~/ then non-placeholder name.
    // Conservative: ~/ followed by path that isn't a template {{…}} → replace first segment
    // only if it matches common personal dirs we keep (Documents, Downloads, Desktop, .config)
    // OR redact any /home-style. For ~/foo/bar where foo isn't a well-known public name,
    // redact foo.
    let known = [
        "documents",
        "downloads",
        "desktop",
        "pictures",
        "music",
        "videos",
        "public",
        ".config",
        ".local",
        ".cache",
    ];
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '~' && i + 1 < chars.len() && chars[i + 1] == '/' {
            out.push('~');
            out.push('/');
            i += 2;
            let start = i;
            while i < chars.len() && chars[i] != '/' && !chars[i].is_whitespace() {
                i += 1;
            }
            let seg: String = chars[start..i].iter().collect();
            if seg.starts_with("{{") || seg.is_empty() {
                out.push_str(&seg);
            } else if known.iter().any(|k| seg.eq_ignore_ascii_case(k)) {
                out.push_str(&seg);
            } else {
                // Personal first segment under ~/ → redact
                out.push_str("<redacted>");
            }
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn regex_replace_email(s: &str) -> String {
    // Simple ASCII email: local@domain.tld
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' && i > 0 {
            let mut left = i;
            while left > 0 {
                let c = bytes[left - 1];
                if c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-' | b'+') {
                    left -= 1;
                } else {
                    break;
                }
            }
            let mut right = i + 1;
            while right < bytes.len() {
                let c = bytes[right];
                if c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-') {
                    right += 1;
                } else {
                    break;
                }
            }
            let domain = &s[i + 1..right];
            if left < i && domain.contains('.') && domain.len() > 3 {
                // Drop already-pushed local-part chars (ASCII → 1 byte = 1 out char).
                let push_back = i - left;
                for _ in 0..push_back {
                    out.pop();
                }
                out.push_str("<redacted@email>");
                i = right;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn read_persist(path: &Path) -> Option<PersistFile> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_persist(
    path: &Path,
    schema_version: &str,
    entries: HashMap<String, CacheEntry>,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let file = PersistFile {
        schema_version: schema_version.to_string(),
        entries,
    };
    let body = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body.as_bytes()).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))?;
    Ok(())
}

fn sanitize_hit(mut hit: Value) -> Value {
    if let Some(obj) = hit.as_object_mut() {
        obj.remove("raw_plan");
        obj.remove("raw_summary");
        obj.remove("slots_schema");
        obj.remove("privacy");
    }
    hit
}

fn entry_from_hit(hit: &Value) -> Option<CacheEntry> {
    let raw_plan = hit.get("raw_plan").cloned()?;
    let steps: Vec<ToolPlanStep> = serde_json::from_value(raw_plan).ok()?;
    let slots_schema: Vec<String> = hit
        .get("slots_schema")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    Some(CacheEntry {
        slots_schema,
        plan: steps,
        summary: hit
            .get("raw_summary")
            .and_then(|v| v.as_str())
            .unwrap_or("LAN SI routine")
            .to_string(),
        confirm_required: hit
            .get("confirm_required")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        privacy: hit
            .get("privacy")
            .and_then(|v| v.as_str())
            .unwrap_or("fleet")
            .to_string(),
        source: "lan".into(),
    })
}

/// Run blocking HTTP off the Tokio worker (reqwest::blocking panics on the runtime).
fn off_runtime<F, R>(f: F) -> R
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::spawn(f)
            .join()
            .unwrap_or_else(|_| panic!("si cache HTTP thread panicked"))
    } else {
        f()
    }
}

fn lan_lookup(template_id: &str, slots: &Value, schema_version: &str) -> Option<Value> {
    let template_id = template_id.to_string();
    let slots = slots.clone();
    let schema_version = schema_version.to_string();
    let bases = peer_bases();
    if bases.is_empty() {
        return None;
    }
    off_runtime(move || {
        for base in bases {
            let url = format!(
                "{base}/api/si-cache/lookup?template_id={}&schema_version={}",
                urlencoding_minimal(&template_id),
                urlencoding_minimal(&schema_version)
            );
            let Ok(client) = reqwest::blocking::Client::builder()
                .timeout(Duration::from_millis(LAN_TIMEOUT_MS))
                .build()
            else {
                continue;
            };
            let mut req = client.get(&url);
            if let Some(obj) = slots.as_object() {
                if !obj.is_empty() {
                    if let Ok(s) = serde_json::to_string(&slots) {
                        req = req.query(&[("slots", s)]);
                    }
                }
            }
            let Ok(resp) = req.send() else { continue };
            if !resp.status().is_success() {
                continue;
            }
            let Ok(v) = resp.json::<Value>() else { continue };
            if v.get("status").and_then(|s| s.as_str()) == Some("HIT") {
                return Some(v);
            }
        }
        None
    })
}

fn fetch_peer_entry(base: &str, template_id: &str) -> Option<CacheEntry> {
    let base = base.to_string();
    let template_id = template_id.to_string();
    off_runtime(move || {
        let url = format!(
            "{}/api/si-cache/entry?template_id={}",
            base.trim_end_matches('/'),
            urlencoding_minimal(&template_id)
        );
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_millis(LAN_TIMEOUT_MS))
            .build()
            .ok()?;
        let resp = client.get(&url).send().ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let v: Value = resp.json().ok()?;
        let plan = v.get("plan").cloned()?;
        let steps = parse_plan_steps(&plan).ok()?;
        Some(CacheEntry {
            slots_schema: v
                .get("slots_schema")
                .and_then(|a| a.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default(),
            plan: steps,
            summary: v
                .get("summary")
                .and_then(|s| s.as_str())
                .unwrap_or("LAN SI routine")
                .to_string(),
            confirm_required: v
                .get("confirm_required")
                .and_then(|b| b.as_bool())
                .unwrap_or(false),
            privacy: v
                .get("privacy")
                .and_then(|s| s.as_str())
                .unwrap_or("fleet")
                .to_string(),
            source: "lan".into(),
        })
    })
}

fn propagate_put(template_id: &str, entry: &CacheEntry) -> Vec<String> {
    let body = json!({
        "template_id": template_id,
        "slots_schema": entry.slots_schema,
        "summary": entry.summary,
        "confirm_required": entry.confirm_required,
        "privacy": entry.privacy,
        "plan": { "steps": entry.plan },
    });
    let bases = peer_bases();
    if bases.is_empty() {
        return Vec::new();
    }
    off_runtime(move || {
        let mut ok = Vec::new();
        let Ok(client) = reqwest::blocking::Client::builder()
            .timeout(Duration::from_millis(LAN_TIMEOUT_MS))
            .build()
        else {
            return ok;
        };
        for base in bases {
            let url = format!("{base}/api/si-cache/entry");
            match client.put(&url).json(&body).send() {
                Ok(resp) if resp.status().is_success() => ok.push(base),
                Ok(resp) => warn!(%base, status = %resp.status(), "si cache peer put failed"),
                Err(e) => warn!(%base, error = %e, "si cache peer put error"),
            }
        }
        ok
    })
}

fn announce_warm(template_id: &str) -> bool {
    crate::irc_mesh::announce_si_cache_warm(template_id)
}

fn urlencoding_minimal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn slots_as_map(slots: &Value) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Some(obj) = slots.as_object() {
        for (k, v) in obj {
            let s = match v {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => other.to_string().trim_matches('"').to_string(),
            };
            out.insert(k.clone(), s);
        }
    }
    out
}

fn render_summary(template: &str, slots: &HashMap<String, String>) -> String {
    let mut out = template.to_string();
    for (k, v) in slots {
        let ph = format!("{{{{{k}}}}}");
        if k == "panel" && !v.is_empty() && !v.starts_with(' ') {
            out = out.replace(&ph, &format!(" ({v})"));
        } else if v.is_empty() && (k == "panel" || k == "query" || k == "package") {
            if k == "package" {
                out = out.replace(&ph, "all packages");
            } else {
                out = out.replace(&ph, "");
            }
        } else {
            out = out.replace(&ph, v);
        }
    }
    while let Some(start) = out.find("{{") {
        if let Some(end) = out[start..].find("}}") {
            out.replace_range(start..start + end + 2, "");
        } else {
            break;
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn render_plan(plan: &[ToolPlanStep], slots: &HashMap<String, String>) -> Vec<Value> {
    plan.iter()
        .map(|step| {
            let mut args = Map::new();
            for (k, v) in &step.args {
                args.insert(k.clone(), render_value(v, slots));
            }
            json!({
                "tool": step.tool,
                "args": args,
                "confirm_required": step.confirm_required,
            })
        })
        .collect()
}

fn render_value(v: &Value, slots: &HashMap<String, String>) -> Value {
    match v {
        Value::String(s) => {
            if let Some(name) = s.strip_prefix("{{").and_then(|x| x.strip_suffix("}}")) {
                return Value::String(slots.get(name).cloned().unwrap_or_default());
            }
            let mut out = s.clone();
            for (k, val) in slots {
                out = out.replace(&format!("{{{{{k}}}}}"), val);
            }
            Value::String(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| render_value(x, slots)).collect()),
        Value::Object(o) => {
            let mut m = Map::new();
            for (k, val) in o {
                m.insert(k.clone(), render_value(val, slots));
            }
            Value::Object(m)
        }
        other => other.clone(),
    }
}

fn parse_plan_steps(plan: &Value) -> Result<Vec<ToolPlanStep>, String> {
    if let Some(steps) = plan.get("steps") {
        return serde_json::from_value(steps.clone())
            .map_err(|e| format!("invalid plan.steps: {e}"));
    }
    if plan.is_array() {
        return serde_json::from_value(plan.clone()).map_err(|e| format!("invalid plan: {e}"));
    }
    Err("plan must be an array of steps or { steps: [...] }".into())
}

/// Deterministic v0 classifier for the demo OS catalog (strict template ids).
pub fn classify_ask(ask: &str) -> Option<(String, Map<String, Value>, f64)> {
    let raw = ask.trim();
    if raw.is_empty() {
        return None;
    }
    let lower = raw.to_ascii_lowercase();

    if let Some(pkg) = extract_after_verbs(&lower, &["remove ", "uninstall ", "delete package "]) {
        if looks_like_package(&pkg) {
            return Some((
                "os.pkg.remove".into(),
                slot_map(&[("package", pkg)]),
                0.9,
            ));
        }
    }

    if lower.contains("update the system")
        || lower == "update system"
        || lower == "system update"
        || lower.starts_with("update all")
    {
        return Some((
            "os.pkg.update".into(),
            slot_map(&[("package", "*")]),
            0.92,
        ));
    }
    if let Some(pkg) = extract_after_verbs(&lower, &["update ", "upgrade "]) {
        if looks_like_package(&pkg) {
            return Some((
                "os.pkg.update".into(),
                slot_map(&[("package", pkg)]),
                0.88,
            ));
        }
    }

    if let Some(pkg) = extract_after_verbs(&lower, &["install ", "get app ", "add package "]) {
        if looks_like_package(&pkg) {
            return Some((
                "os.pkg.install".into(),
                slot_map(&[("package", pkg)]),
                0.92,
            ));
        }
    }

    if lower.contains("shut down")
        || lower.contains("shutdown")
        || lower.contains("power off")
        || lower == "halt"
    {
        return Some(("os.sys.shutdown".into(), Map::new(), 0.95));
    }

    if lower.contains("restart") || lower.contains("reboot") {
        return Some(("os.sys.restart".into(), Map::new(), 0.95));
    }

    if lower.contains("receiver mode") && (lower.contains("leave") || lower.contains("exit")) {
        return Some(("os.mesh.receiver_leave".into(), Map::new(), 0.9));
    }
    if lower.contains("receiver mode")
        || lower.contains("enter receiver")
        || lower.contains("go into receiver")
    {
        return Some(("os.mesh.receiver_enter".into(), Map::new(), 0.9));
    }

    if lower.contains("mesh") || lower.contains("fleet status") || lower.contains("on the mesh") {
        return Some(("os.mesh.status".into(), Map::new(), 0.85));
    }

    if lower.contains("connect to wifi")
        || lower.contains("connect to wi-fi")
        || lower.contains("connect to wi‑fi")
        || lower.contains("join wifi")
        || lower.contains("join wi-fi")
    {
        let ssid = extract_ssid(&raw, &lower).unwrap_or_else(|| "HomeNet".into());
        return Some((
            "os.net.wifi_connect".into(),
            slot_map(&[("ssid", ssid)]),
            0.9,
        ));
    }

    if lower.contains("list wifi")
        || lower.contains("list wi-fi")
        || lower.contains("wifi networks")
        || lower.contains("wi-fi networks")
        || lower.contains("scan wifi")
    {
        return Some(("os.net.wifi_list".into(), Map::new(), 0.9));
    }

    if lower.contains("network status")
        || lower.contains("net status")
        || (lower.contains("network") && lower.contains("status"))
    {
        return Some(("os.net.status".into(), Map::new(), 0.88));
    }

    if lower.contains("open settings")
        || lower.contains("open setting")
        || lower.starts_with("settings")
    {
        let panel = if lower.contains("wifi") || lower.contains("wi-fi") || lower.contains("wi‑fi")
        {
            "wifi"
        } else if lower.contains("network") {
            "network"
        } else if lower.contains("display") {
            "display"
        } else {
            ""
        };
        let mut slots = Map::new();
        if !panel.is_empty() {
            slots.insert("panel".into(), Value::String(panel.into()));
        }
        return Some(("os.settings.open".into(), slots, 0.9));
    }

    if lower.contains("what apps")
        || lower.contains("list apps")
        || lower.contains("installed apps")
        || lower.contains("apps do i have")
    {
        return Some(("os.apps.list".into(), Map::new(), 0.88));
    }

    if lower.contains("disk space")
        || lower.contains("system status")
        || lower.contains("sys status")
        || lower == "status"
        || (lower.contains("disk") && lower.contains("status"))
        || lower.contains("uptime")
        || lower.contains("how much memory")
    {
        return Some(("os.sys.status".into(), Map::new(), 0.9));
    }

    None
}

fn slot_map(pairs: &[(&str, impl AsRef<str>)]) -> Map<String, Value> {
    let mut m = Map::new();
    for (k, v) in pairs {
        m.insert((*k).into(), Value::String(v.as_ref().to_string()));
    }
    m
}

fn extract_after_verbs(lower: &str, verbs: &[&str]) -> Option<String> {
    for v in verbs {
        if let Some(idx) = lower.find(v) {
            let rest = lower[idx + v.len()..].trim();
            let token = rest
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_' && c != '*')
                .to_string();
            if !token.is_empty() {
                return Some(token);
            }
        }
    }
    None
}

fn looks_like_package(s: &str) -> bool {
    !s.is_empty()
        && s.len() < 64
        && !matches!(
            s,
            "the" | "a" | "an" | "my" | "this" | "that" | "system" | "all"
        )
}

fn extract_ssid(raw: &str, lower: &str) -> Option<String> {
    if let Some(start) = raw.find('"') {
        if let Some(end) = raw[start + 1..].find('"') {
            let s = raw[start + 1..start + 1 + end].trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    for marker in ["wi-fi ", "wifi ", "wi‑fi ", "network "] {
        if let Some(idx) = lower.rfind(marker) {
            let rest = raw[idx + marker.len()..].trim();
            let token = rest
                .split_whitespace()
                .take(3)
                .collect::<Vec<_>>()
                .join(" ")
                .trim_matches(|c: char| c == '.' || c == '?' || c == '!')
                .to_string();
            if !token.is_empty()
                && !token.eq_ignore_ascii_case("network")
                && !token.eq_ignore_ascii_case("networks")
            {
                return Some(token);
            }
        }
    }
    if let Some(idx) = lower.find("connect to ") {
        let rest = raw[idx + "connect to ".len()..].trim();
        let cleaned = rest
            .trim_start_matches(|c: char| c.is_ascii_whitespace())
            .trim_start_matches("Wi-Fi ")
            .trim_start_matches("Wi‑Fi ")
            .trim_start_matches("wifi ")
            .trim_start_matches("WiFi ")
            .trim_matches(|c: char| c == '.' || c == '?' || c == '!')
            .trim()
            .to_string();
        if !cleaned.is_empty() {
            return Some(cleaned);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn unique_persist() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!(
            "si-routine-cache-test-{}-{n}.json",
            std::process::id()
        ))
    }

    fn store_with_path(path: PathBuf) -> SiRoutineStore {
        // Bypass OnceLock + env: explicit path avoids parallel-test races on
        // RELAY_SI_CACHE_PATH.
        SiRoutineStore::load_at(path)
    }

    #[test]
    fn seed_has_fourteen_routines() {
        assert_eq!(store().seed_count(), 14);
    }

    #[test]
    fn seed_hit_after_empty_persist() {
        // Fresh install: no durable store file → still HIT from distro seed.
        let path = unique_persist();
        let _ = std::fs::remove_file(&path);
        assert!(!path.exists());
        let s = store_with_path(path.clone());
        assert_eq!(s.seed_count(), 14);
        let hit = s.lookup("os.sys.shutdown", &json!({}), Some("1"));
        assert_eq!(hit["status"], "HIT");
        assert_eq!(hit["source"], "distro");
        assert_eq!(hit["plan"]["steps"][0]["tool"], "os_sys_shutdown");
        let hit2 = s.lookup("os.pkg.install", &json!({ "package": "vlc" }), None);
        assert_eq!(hit2["status"], "HIT");
        assert_eq!(hit2["source"], "distro");
        assert_eq!(hit2["plan"]["steps"][0]["args"]["package"], "vlc");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn redact_home_paths_and_email_for_distro() {
        assert_eq!(
            redact_for_distro("see /home/ari/secret/notes.txt"),
            "see /home/<redacted>/secret/notes.txt"
        );
        assert_eq!(
            redact_for_distro("open /Users/jane/Desktop/x"),
            "open /Users/<redacted>/Desktop/x"
        );
        assert!(redact_for_distro("mail me at ari@example.com please").contains("<redacted@email>"));
        assert!(!redact_for_distro("mail me at ari@example.com please").contains("ari@example.com"));
        // Well-known ~/ dirs kept; personal first segment redacted
        assert_eq!(
            redact_for_distro("~/Downloads/old.zip"),
            "~/Downloads/old.zip"
        );
        assert_eq!(
            redact_for_distro("~/my-private-stuff/a"),
            "~/<redacted>/a"
        );
        // Demo seed summaries stay clean
        assert_eq!(
            redact_for_distro("Install package {{package}}"),
            "Install package {{package}}"
        );
    }

    #[test]
    fn distro_put_redacts_summary() {
        let path = unique_persist();
        let _ = std::fs::remove_file(&path);
        let s = store_with_path(path.clone());
        let put = s
            .put_with_confirm(
                "os.demo.pii",
                &["path".into()],
                json!({ "steps": [{ "tool": "os_sys_status", "args": { "note": "/home/bob/x" }, "confirm_required": false }] }),
                Some("Touch /home/bob/x for bob@evil.test".into()),
                "distro",
                false,
                true,
            )
            .unwrap();
        assert_eq!(put["stored"], true);
        assert_eq!(put["redacted"], true);
        let hit = s.lookup_local("os.demo.pii", &json!({ "path": "x" })).unwrap();
        let summary = hit["plan"]["summary"].as_str().unwrap_or("");
        assert!(!summary.contains("/home/bob"));
        assert!(summary.contains("/home/<redacted>"));
        assert!(!summary.contains("bob@evil.test"));
        let note = hit["plan"]["steps"][0]["args"]["note"].as_str().unwrap_or("");
        assert_eq!(note, "/home/<redacted>/x");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn classify_shutdown_and_install() {
        let s = store().classify("Shut down");
        assert_eq!(s["template_id"], "os.sys.shutdown");

        let i = store().classify("Install Firefox");
        assert_eq!(i["template_id"], "os.pkg.install");
        assert_eq!(i["slots"]["package"], "firefox");
    }

    #[test]
    fn lookup_hit_rebinding_slots() {
        let hit = store().lookup(
            "os.pkg.install",
            &json!({ "package": "vlc" }),
            Some("1"),
        );
        assert_eq!(hit["status"], "HIT");
        assert_eq!(hit["source"], "distro");
        let steps = hit["plan"]["steps"].as_array().unwrap();
        assert_eq!(steps[0]["tool"], "os_pkg_install");
        assert_eq!(steps[0]["args"]["package"], "vlc");
        assert_eq!(steps[0]["confirm_required"], true);
    }

    #[test]
    fn lookup_miss_unknown_template() {
        let miss = store().lookup("os.fs.delete", &json!({}), None);
        assert_eq!(miss["status"], "MISS");
        assert_eq!(miss["backend"], "deferred");
    }

    #[test]
    fn non_os_classify() {
        let v = store().classify("Explain quantum entanglement");
        assert_eq!(v["kind"], "non_os");
    }

    #[test]
    fn persist_round_trip_local_put() {
        let path = unique_persist();
        let _ = std::fs::remove_file(&path);
        let s = store_with_path(path.clone());
        let put = s
            .put_with_confirm(
                "os.demo.custom",
                &["x".into()],
                json!({ "steps": [{ "tool": "os_sys_status", "args": {}, "confirm_required": false }] }),
                Some("Custom {{x}}".into()),
                "local",
                false,
                false,
            )
            .unwrap();
        assert_eq!(put["stored"], true);
        assert!(path.exists());

        let s2 = store_with_path(path.clone());
        let hit = s2.lookup_local("os.demo.custom", &json!({ "x": "1" })).unwrap();
        assert_eq!(hit["status"], "HIT");
        assert_eq!(hit["source"], "local");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn fleet_put_requires_confirm() {
        let path = unique_persist();
        let _ = std::fs::remove_file(&path);
        let s = store_with_path(path.clone());
        let err = s
            .put_with_confirm(
                "os.demo.fleet",
                &[],
                json!({ "steps": [{ "tool": "os_sys_status", "args": {}, "confirm_required": false }] }),
                None,
                "fleet",
                false,
                false,
            )
            .unwrap_err();
        assert!(err.contains("confirm"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn accept_peer_entry_and_invalidate() {
        let path = unique_persist();
        let _ = std::fs::remove_file(&path);
        let s = store_with_path(path.clone());
        let body = json!({
            "template_id": "os.demo.lan",
            "slots_schema": ["x"],
            "summary": "LAN {{x}}",
            "privacy": "fleet",
            "confirm_required": false,
            "plan": { "steps": [{ "tool": "os_sys_status", "args": {}, "confirm_required": false }] },
        });
        let stored = s.accept_peer_entry(&body).unwrap();
        assert_eq!(stored["source"], "lan");
        let hit = s.lookup_local("os.demo.lan", &json!({ "x": "a" })).unwrap();
        assert_eq!(hit["source"], "lan");
        let inv = s.invalidate("os.demo.lan");
        assert_eq!(inv["invalidated"], true);
        assert!(s.lookup_local("os.demo.lan", &json!({})).is_none());
        // Distro seed must not invalidate
        let inv_seed = s.invalidate("os.sys.shutdown");
        assert_eq!(inv_seed["invalidated"], false);
        let _ = std::fs::remove_file(&path);
    }
}
